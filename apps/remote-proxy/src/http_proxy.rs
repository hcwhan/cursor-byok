//! Local HTTP/1.1 proxy that routes Cursor domains over iroh QUIC to desktop BYOK
//! and forwards all other traffic to an optional upstream local proxy (e.g. mihomo) or direct.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use remote_link::proxy_tunnel::ProxyTunnelClient;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_DIAL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamProxy {
    pub addr: String,
    pub auth_header: Option<String>,
}

impl UpstreamProxy {
    /// Parses an `http://[user:pass@]host:port` upstream proxy URL, refusing any
    /// URL that points back at `listen_addr` to prevent forwarding loops.
    pub fn parse(raw: &str, listen_addr: SocketAddr) -> Result<Option<Self>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let parsed =
            url::Url::parse(trimmed).map_err(|err| format!("invalid upstream proxy URL: {err}"))?;
        if parsed.scheme() != "http" {
            return Err(format!(
                "upstream proxy must use http:// (got {}://)",
                parsed.scheme()
            ));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| "upstream proxy URL is missing host".to_owned())?;
        let port = parsed.port().unwrap_or(80);
        if is_loopback_host(host) && port == listen_addr.port() {
            return Ok(None);
        }
        let addr = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let auth_header = if !parsed.username().is_empty() || parsed.password().is_some() {
            let creds = format!("{}:{}", parsed.username(), parsed.password().unwrap_or(""));
            Some(format!("Basic {}", STANDARD.encode(creds)))
        } else {
            None
        };
        Ok(Some(Self { addr, auth_header }))
    }
}

#[derive(Clone)]
pub struct ProxyConfig {
    pub tunnel: ProxyTunnelClient,
    pub upstream: Option<UpstreamProxy>,
}

pub fn is_cursor_host(host: &str) -> bool {
    let host = host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host == "api.cursor.com" || host.ends_with(".cursor.sh")
}

pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().strip_suffix('.').unwrap_or(host.trim());
    let address = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || address
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub async fn serve(listener: TcpListener, config: Arc<ProxyConfig>) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "accept failed on local proxy listener");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let config = config.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_client(stream, config).await {
                tracing::debug!(%peer, %error, "proxy client closed");
            }
        });
    }
}

async fn handle_client(mut client: TcpStream, config: Arc<ProxyConfig>) -> std::io::Result<()> {
    let Some((head_bytes, leftover)) = read_http_head(&mut client).await? else {
        return Ok(());
    };
    let head_text = std::str::from_utf8(&head_bytes)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF8 HTTP head"))?;
    let mut lines = head_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or("HTTP/1.1");

    if method.is_empty() || target.is_empty() {
        let _ = client
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(client, &config, target, head_text, &leftover).await
    } else {
        handle_plain_http(
            client, &config, method, target, version, head_text, &leftover,
        )
        .await
    }
}

async fn handle_connect(
    mut client: TcpStream,
    config: &ProxyConfig,
    authority: &str,
    raw_head: &str,
    leftover: &[u8],
) -> std::io::Result<()> {
    let (host, port) = split_host_port(authority, 443);
    let normalized_target = format_host_port(&host, port);

    if is_cursor_host(&host) && port == 443 {
        // Answer CONNECT on loopback immediately (<1ms) so Node's strict 5000ms
        // proxyTunnelTimeout never aborts BidiAppend during transient WAN jitter;
        // TLS bytes flow over an independent QUIC stream as soon as it opens.
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        let mut quic = match config.tunnel.open_stream(&normalized_target).await {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(target = %normalized_target, %error, "QUIC stream open failed");
                return Err(std::io::Error::other(error.to_string()));
            }
        };
        if !leftover.is_empty() {
            quic.write_all(leftover).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut quic).await;
        return Ok(());
    }

    if !is_loopback_host(&host) {
        if let Some(upstream) = &config.upstream {
            return forward_to_upstream(client, upstream, raw_head, leftover).await;
        }
    }

    let mut target_stream = match tokio::time::timeout(
        UPSTREAM_DIAL_TIMEOUT,
        TcpStream::connect(&normalized_target),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await;
            return Err(error);
        }
        Err(_) => {
            let _ = client
                .write_all(b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n")
                .await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "direct CONNECT timed out",
            ));
        }
    };
    let _ = target_stream.set_nodelay(true);
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    if !leftover.is_empty() {
        target_stream.write_all(leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut target_stream).await;
    Ok(())
}

async fn handle_plain_http(
    mut client: TcpStream,
    config: &ProxyConfig,
    method: &str,
    target: &str,
    version: &str,
    raw_head: &str,
    leftover: &[u8],
) -> std::io::Result<()> {
    let Ok(parsed) = url::Url::parse(target) else {
        let _ = client
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Ok(());
    };
    let host = parsed.host_str().unwrap_or_default().to_owned();
    let port = parsed.port_or_known_default().unwrap_or(80);

    if !is_loopback_host(&host) {
        if let Some(upstream) = &config.upstream {
            return forward_to_upstream(client, upstream, raw_head, leftover).await;
        }
    }

    let dial_target = format_host_port(&host, port);
    let mut remote =
        match tokio::time::timeout(UPSTREAM_DIAL_TIMEOUT, TcpStream::connect(&dial_target)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return Err(error);
            }
            Err(_) => {
                let _ = client
                    .write_all(b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "direct HTTP dial timed out",
                ));
            }
        };
    let _ = remote.set_nodelay(true);

    let mut origin_path = parsed.path().to_owned();
    if origin_path.is_empty() {
        origin_path.push('/');
    }
    if let Some(query) = parsed.query() {
        origin_path.push('?');
        origin_path.push_str(query);
    }
    let rewritten = rewrite_headers(
        raw_head,
        Some(&format!("{method} {origin_path} {version}")),
        None,
    );
    remote.write_all(rewritten.as_bytes()).await?;
    if !leftover.is_empty() {
        remote.write_all(leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
    Ok(())
}

async fn forward_to_upstream(
    mut client: TcpStream,
    upstream: &UpstreamProxy,
    raw_head: &str,
    leftover: &[u8],
) -> std::io::Result<()> {
    let mut upstream_stream =
        match tokio::time::timeout(UPSTREAM_DIAL_TIMEOUT, TcpStream::connect(&upstream.addr)).await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return Err(error);
            }
            Err(_) => {
                let _ = client
                    .write_all(b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "upstream proxy dial timed out",
                ));
            }
        };
    let _ = upstream_stream.set_nodelay(true);
    let forwarded = rewrite_headers(raw_head, None, upstream.auth_header.as_deref());
    upstream_stream.write_all(forwarded.as_bytes()).await?;
    if !leftover.is_empty() {
        upstream_stream.write_all(leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream_stream).await;
    Ok(())
}

fn rewrite_headers(
    raw_head: &str,
    replace_first_line: Option<&str>,
    upstream_auth: Option<&str>,
) -> String {
    let mut lines = raw_head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut out = String::with_capacity(raw_head.len() + 64);
    out.push_str(replace_first_line.unwrap_or(first));
    out.push_str("\r\n");
    for line in lines {
        if line.is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("proxy-authorization:") || lower.starts_with("proxy-connection:") {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if let Some(auth) = upstream_auth {
        out.push_str("Proxy-Authorization: ");
        out.push_str(auth);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out
}

async fn read_http_head(
    client: &mut (impl tokio::io::AsyncRead + Unpin),
) -> std::io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let mut search_from = 0;
    let read_fut = async {
        loop {
            if let Some(pos) = find_header_end(&buffer[search_from..]) {
                let leftover = buffer.split_off(search_from + pos);
                return Ok(Some((buffer, leftover)));
            }
            if buffer.len() >= MAX_HEADER_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "HTTP proxy request header too large",
                ));
            }
            // Only the last three old bytes can start a delimiter spanning reads.
            search_from = buffer.len().saturating_sub(3);
            let limit = chunk.len().min(MAX_HEADER_BYTES - buffer.len());
            let n = client.read(&mut chunk[..limit]).await?;
            if n == 0 {
                return Ok(None);
            }
            buffer.extend_from_slice(&chunk[..n]);
        }
    };
    tokio::time::timeout(HEADER_READ_TIMEOUT, read_fut)
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "reading HTTP head timed out")
        })?
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

fn split_host_port(authority: &str, default_port: u16) -> (String, u16) {
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(default_port);
            return (host.to_owned(), port);
        }
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if let Ok(port) = port_str.parse::<u16>() {
            return (host.to_owned(), port);
        }
    }
    (authority.to_owned(), default_port)
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remote_link::{proxy_tunnel::ProxyTunnelHost, Identity};

    async fn mock_byok_proxy(expected_auth: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let Some((head, leftover)) = read_http_head(&mut sock).await.unwrap() else {
                        return;
                    };
                    let text = String::from_utf8_lossy(&head);
                    if !text.contains(&format!("Proxy-Authorization: {expected_auth}")) {
                        let _ = sock.write_all(b"HTTP/1.1 407 Auth Required\r\n\r\n").await;
                        return;
                    }
                    let target = text
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or_default()
                        .to_owned();
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let mut payload = leftover;
                    if payload.is_empty() {
                        let mut buf = [0u8; 64];
                        if let Ok(n) = sock.read(&mut buf).await {
                            payload.extend_from_slice(&buf[..n]);
                        }
                    }
                    let reply = format!("byok:{target}:{}", String::from_utf8_lossy(&payload));
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        addr
    }

    async fn mock_local_upstream_proxy() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let Some((head, _)) = read_http_head(&mut sock).await.unwrap() else {
                        return;
                    };
                    let text = String::from_utf8_lossy(&head);
                    assert!(
                        !text
                            .to_ascii_lowercase()
                            .contains("proxy-authorization: basic ynlvaw"),
                        "BYOK client auth must be stripped before chaining to upstream"
                    );
                    let target = text
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or_default()
                        .to_owned();
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let mut buf = [0u8; 64];
                    if let Ok(n) = sock.read(&mut buf).await {
                        let reply =
                            format!("mihomo:{target}:{}", String::from_utf8_lossy(&buf[..n]));
                        let _ = sock.write_all(reply.as_bytes()).await;
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn only_loopback_names_and_addresses_skip_the_upstream() {
        for host in ["127.example.org", "127.0.0.1.example.org"] {
            assert!(!is_loopback_host(host), "{host}");
        }
        for host in ["LOCALHOST.", "127.0.0.2", "[::1]"] {
            assert!(is_loopback_host(host), "{host}");
        }
    }

    #[test]
    fn invalid_upstream_errors_do_not_expose_credentials() {
        let listen = "127.0.0.1:8080".parse().unwrap();
        let error = UpstreamProxy::parse("http://user:secret@host:invalid", listen).unwrap_err();
        assert!(!error.contains("secret"));
    }

    #[tokio::test]
    async fn header_limit_applies_to_the_terminator_not_the_body() {
        for size in [MAX_HEADER_BYTES, MAX_HEADER_BYTES + 1] {
            let mut bytes = vec![b'x'; size - 4];
            bytes.extend_from_slice(b"\r\n\r\nbody");
            let mut reader = tokio::io::BufReader::with_capacity(63, bytes.as_slice());
            // Chain the first byte separately so the final read straddles the cap.
            let mut parts = (&b"x"[..]).chain(&mut reader);
            let result = read_http_head(&mut parts).await;
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        }
        let mut bytes = vec![b'x'; MAX_HEADER_BYTES - 4];
        bytes.extend_from_slice(b"\r\n\r\nbody");
        let mut reader = bytes.as_slice();
        let (head, mut body) = read_http_head(&mut reader).await.unwrap().unwrap();
        body.extend_from_slice(reader);
        assert_eq!(head.len(), MAX_HEADER_BYTES);
        assert_eq!(body, b"body");
    }

    #[test]
    fn upstream_proxy_refuses_loopback_self_loop() {
        let listen: SocketAddr = "127.0.0.1:26510".parse().unwrap();
        assert_eq!(
            UpstreamProxy::parse("http://127.0.0.1:26510", listen).unwrap(),
            None
        );
        assert_eq!(
            UpstreamProxy::parse("http://localhost:26510", listen).unwrap(),
            None
        );
        let upstream = UpstreamProxy::parse("http://127.0.0.1:7890", listen)
            .unwrap()
            .unwrap();
        assert_eq!(upstream.addr, "127.0.0.1:7890");
        assert_eq!(upstream.auth_header, None);
    }

    #[tokio::test]
    async fn cursor_hosts_route_via_quic_while_other_hosts_chain_to_local_upstream_proxy() {
        let byok_addr = mock_byok_proxy("Basic YnlvazpzZWNyZXQ=").await;
        let mihomo_addr = mock_local_upstream_proxy().await;

        let host = ProxyTunnelHost::start(
            None,
            &Identity::generate(),
            "tunnel-secret".into(),
            byok_addr,
            "Basic YnlvazpzZWNyZXQ=".into(),
        )
        .await
        .unwrap();
        let client = ProxyTunnelClient::bind(host.ticket()).await.unwrap();

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let config = Arc::new(ProxyConfig {
            tunnel: client.clone(),
            upstream: Some(UpstreamProxy {
                addr: mihomo_addr.to_string(),
                auth_header: None,
            }),
        });
        let server_task = tokio::spawn(serve(proxy_listener, config));

        // 1. Cursor host must answer CONNECT immediately and route over iroh QUIC to BYOK.
        let mut c1 = TcpStream::connect(proxy_addr).await.unwrap();
        c1.write_all(b"CONNECT api2.cursor.sh:443 HTTP/1.1\r\nHost: api2.cursor.sh:443\r\nProxy-Authorization: Basic YnlvazpvbGQ=\r\n\r\n").await.unwrap();
        let (head1, _) = read_http_head(&mut c1).await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&head1).starts_with("HTTP/1.1 200"));
        c1.write_all(b"tls-cursor").await.unwrap();
        let mut resp1 = Vec::new();
        c1.read_to_end(&mut resp1).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&resp1),
            "byok:api2.cursor.sh:443:tls-cursor"
        );

        // 2. Non-Cursor host must chain transparently to local upstream proxy (mihomo).
        let mut c2 = TcpStream::connect(proxy_addr).await.unwrap();
        c2.write_all(b"CONNECT github.com:443 HTTP/1.1\r\nHost: github.com:443\r\nProxy-Authorization: Basic YnlvazpvbGQ=\r\n\r\n").await.unwrap();
        let (head2, _) = read_http_head(&mut c2).await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&head2).starts_with("HTTP/1.1 200"));
        c2.write_all(b"tls-github").await.unwrap();
        let mut resp2 = Vec::new();
        c2.read_to_end(&mut resp2).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&resp2),
            "mihomo:github.com:443:tls-github"
        );

        server_task.abort();
        client.close().await;
        host.stop().await;
    }
}
