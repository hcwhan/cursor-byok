//! Multiplexes HTTP proxy CONNECT streams over an authenticated iroh QUIC link.
//!
//! Each remote CONNECT tunnel opens its own independent QUIC bidirectional stream
//! on a single persistent connection to the desktop BYOK instance, eliminating
//! SSH TCP head-of-line blocking and surviving NAT/IP changes.

use std::{
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use iroh::{
    endpoint::{presets, Connection, RecvStream, SendStream},
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMode, SecretKey, TransportAddr,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    sync::Mutex,
};

use crate::{lost, Error, Identity, Relay, Result};

const PROXY_ALPN: &[u8] = b"cursor-byok/proxy-tunnel/1";
const TICKET_PREFIX: &str = "byok-tunnel://";
const ONLINE_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const PORT_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SECRET_BYTES: usize = 256;
const MAX_TARGET_BYTES: usize = 512;

/// Connection information handed to `byok-remote-proxy` on a remote host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProxyTicket {
    #[serde(rename = "k")]
    pub key: EndpointId,
    #[serde(rename = "s")]
    pub secret: String,
    #[serde(rename = "a", default)]
    pub addresses: Vec<SocketAddr>,
    #[serde(rename = "r", skip_serializing_if = "Option::is_none", default)]
    pub relay: Option<Relay>,
}

impl ProxyTicket {
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("proxy ticket is plain data");
        format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let invalid = |error: &dyn std::fmt::Display| Error::Ticket(error.to_string());
        let data = raw
            .trim()
            .strip_prefix(TICKET_PREFIX)
            .ok_or_else(|| invalid(&"not a byok-tunnel:// ticket"))?;
        let json = URL_SAFE_NO_PAD.decode(data).map_err(|err| invalid(&err))?;
        let ticket: Self = serde_json::from_slice(&json).map_err(|err| invalid(&err))?;
        if ticket.secret.is_empty() || ticket.secret.len() > MAX_SECRET_BYTES {
            return Err(invalid(&"invalid tunnel secret length"));
        }
        Ok(ticket)
    }
}

/// Combined bidirectional QUIC stream implementing `AsyncRead + AsyncWrite`.
pub struct BiStream {
    send: SendStream,
    recv: RecvStream,
}

impl BiStream {
    pub fn new(send: SendStream, recv: RecvStream) -> Self {
        Self { send, recv }
    }
}

impl AsyncRead for BiStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.recv).poll_read(cx, buf)
    }
}

impl AsyncWrite for BiStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.send)
            .poll_write(cx, buf)
            .map_err(std::io::Error::other)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.send).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.send).poll_shutdown(cx)
    }
}

/// Desktop-side QUIC acceptor that bridges authenticated streams into the local
/// BYOK HTTP CONNECT proxy (e.g. `hudsucker` ssh_proxy on loopback).
pub struct ProxyTunnelHost {
    endpoint: Endpoint,
    relay: Option<Relay>,
    secret: String,
    task: tokio::task::JoinHandle<()>,
}

impl ProxyTunnelHost {
    pub async fn start(
        relay: Option<Relay>,
        identity: &Identity,
        secret: String,
        local_proxy_addr: SocketAddr,
        proxy_authorization: String,
    ) -> Result<Self> {
        let key = SecretKey::from_bytes(&identity.key);
        let endpoint = match identity.port {
            0 => bind_proxy_endpoint(relay.as_ref(), key, 0).await?,
            port => match bind_at_port(relay.as_ref(), &key, port).await {
                Some(ep) => ep,
                None => bind_proxy_endpoint(relay.as_ref(), key, 0).await?,
            },
        };
        if relay.is_some()
            && tokio::time::timeout(ONLINE_TIMEOUT, endpoint.online())
                .await
                .is_err()
        {
            tracing::warn!("proxy tunnel relay was not reached within timeout");
        }
        let accept_endpoint = endpoint.clone();
        let expected_secret = Arc::new(secret.clone());
        let auth_header = Arc::new(proxy_authorization);
        let task = tokio::spawn(async move {
            while let Some(incoming) = accept_endpoint.accept().await {
                let secret = expected_secret.clone();
                let auth = auth_header.clone();
                tokio::spawn(async move {
                    let connection = match incoming.await {
                        Ok(conn) => conn,
                        Err(error) => {
                            tracing::debug!(%error, "proxy tunnel incoming connection failed");
                            return;
                        }
                    };
                    serve_connection(connection, secret, local_proxy_addr, auth).await;
                });
            }
        });
        Ok(Self {
            endpoint,
            relay,
            secret,
            task,
        })
    }

    pub fn port(&self) -> Option<u16> {
        self.endpoint
            .bound_sockets()
            .iter()
            .find(|socket| socket.is_ipv4())
            .map(SocketAddr::port)
    }

    pub fn ticket(&self) -> ProxyTicket {
        ProxyTicket {
            key: self.endpoint.id(),
            secret: self.secret.clone(),
            addresses: self.endpoint.addr().ip_addrs().copied().collect(),
            relay: self.relay.clone(),
        }
    }

    pub async fn stop(self) {
        self.task.abort();
        self.endpoint.close().await;
    }
}

/// Remote-side QUIC client that keeps a persistent multiplexed connection to the
/// desktop `ProxyTunnelHost` and opens independent streams per CONNECT target.
#[derive(Clone)]
pub struct ProxyTunnelClient {
    endpoint: Endpoint,
    ticket: ProxyTicket,
    connection: Arc<Mutex<Option<Connection>>>,
}

impl ProxyTunnelClient {
    pub async fn bind(ticket: ProxyTicket) -> Result<Self> {
        let endpoint = bind_proxy_endpoint(ticket.relay.as_ref(), SecretKey::generate(), 0).await?;
        if ticket.relay.is_some()
            && tokio::time::timeout(ONLINE_TIMEOUT, endpoint.online())
                .await
                .is_err()
        {
            tracing::warn!("remote proxy relay did not come online before timeout");
        }
        Ok(Self {
            endpoint,
            ticket,
            connection: Arc::new(Mutex::new(None)),
        })
    }

    /// Pre-warms the persistent QUIC connection and returns whether a direct IP
    /// path is already active.
    pub async fn connect_now(&self) -> Result<bool> {
        let conn = self.get_or_dial(false).await?;
        Ok(conn
            .paths()
            .into_iter()
            .any(|path| path.is_selected() && path.is_ip()))
    }

    /// Opens an independent authenticated QUIC bidirectional stream targeting
    /// `host:port` on the desktop BYOK proxy.
    pub async fn open_stream(&self, target: &str) -> Result<BiStream> {
        if !valid_tunnel_target(target) {
            return Err(Error::Connection("invalid proxy tunnel target".into()));
        }
        let mut last_error = None;
        for force_reconnect in [false, true] {
            let conn = match self.get_or_dial(force_reconnect).await {
                Ok(conn) => conn,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            match conn.open_bi().await {
                Ok((mut send, recv)) => {
                    if let Err(error) =
                        write_stream_header(&mut send, &self.ticket.secret, target).await
                    {
                        last_error = Some(error);
                        continue;
                    }
                    return Ok(BiStream::new(send, recv));
                }
                Err(error) => {
                    last_error = Some(lost(error));
                }
            }
        }
        Err(last_error.unwrap_or_else(|| lost("failed to open QUIC proxy stream")))
    }

    async fn get_or_dial(&self, force_reconnect: bool) -> Result<Connection> {
        let mut guard = self.connection.lock().await;
        if !force_reconnect {
            if let Some(existing) = guard.as_ref() {
                if existing.close_reason().is_none() {
                    return Ok(existing.clone());
                }
            }
        }
        let mut addresses: Vec<_> = self
            .ticket
            .addresses
            .iter()
            .copied()
            .map(TransportAddr::Ip)
            .collect();
        if let Some(relay) = &self.ticket.relay {
            addresses.push(TransportAddr::Relay(relay.url()?));
        }
        let addr = EndpointAddr::from_parts(self.ticket.key, addresses);
        let conn = tokio::time::timeout(DIAL_TIMEOUT, self.endpoint.connect(addr, PROXY_ALPN))
            .await
            .map_err(|_| lost("timed out dialing desktop BYOK over QUIC"))?
            .map_err(lost)?;
        *guard = Some(conn.clone());
        Ok(conn)
    }

    pub async fn close(&self) {
        if let Some(conn) = self.connection.lock().await.take() {
            conn.close(0u8.into(), b"shutdown");
        }
        self.endpoint.close().await;
    }
}

async fn serve_connection(
    connection: Connection,
    expected_secret: Arc<String>,
    local_proxy_addr: SocketAddr,
    proxy_authorization: Arc<String>,
) {
    loop {
        let (send, mut recv) = match connection.accept_bi().await {
            Ok(pair) => pair,
            Err(_) => break,
        };
        let secret = expected_secret.clone();
        let auth = proxy_authorization.clone();
        let conn = connection.clone();
        tokio::spawn(async move {
            let header =
                match tokio::time::timeout(HEADER_TIMEOUT, read_stream_header(&mut recv)).await {
                    Ok(Ok(header)) => header,
                    _ => return,
                };
            if !constant_time_eq(header.0.as_bytes(), secret.as_bytes()) {
                tracing::warn!("rejected unauthorized proxy tunnel stream");
                conn.close(1u8.into(), b"unauthorized");
                return;
            }
            let target = header.1;
            if let Err(error) =
                bridge_to_local_proxy(&target, local_proxy_addr, &auth, BiStream::new(send, recv))
                    .await
            {
                tracing::debug!(%target, %error, "proxy tunnel stream ended");
            }
        });
    }
}

async fn bridge_to_local_proxy(
    target: &str,
    local_proxy_addr: SocketAddr,
    proxy_authorization: &str,
    mut quic: BiStream,
) -> std::io::Result<()> {
    let mut local = TcpStream::connect(local_proxy_addr).await?;
    let _ = local.set_nodelay(true);
    let connect_req = format!(
        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: {proxy_authorization}\r\n\r\n"
    );
    local.write_all(connect_req.as_bytes()).await?;

    // Read the local proxy's CONNECT status and headers before splicing raw TLS bytes.
    let mut response = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        if response.len() >= 8192 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "local proxy CONNECT response header too large",
            ));
        }
        if local.read_exact(&mut byte).await.is_err() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "local proxy closed before CONNECT response",
            ));
        }
        response.push(byte[0]);
    }
    let first_line = response
        .split(|&b| b == b'\n')
        .next()
        .and_then(|line| std::str::from_utf8(line).ok())
        .unwrap_or_default();
    if !first_line.contains(" 200") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "local proxy rejected CONNECT {target}: {}",
                first_line.trim()
            ),
        ));
    }
    let _ = tokio::io::copy_bidirectional(&mut quic, &mut local).await;
    Ok(())
}

async fn write_stream_header(send: &mut SendStream, secret: &str, target: &str) -> Result<()> {
    let secret_bytes = secret.as_bytes();
    let target_bytes = target.as_bytes();
    let mut buf = Vec::with_capacity(4 + secret_bytes.len() + target_bytes.len());
    buf.extend_from_slice(&(secret_bytes.len() as u16).to_be_bytes());
    buf.extend_from_slice(secret_bytes);
    buf.extend_from_slice(&(target_bytes.len() as u16).to_be_bytes());
    buf.extend_from_slice(target_bytes);
    send.write_all(&buf).await.map_err(lost)
}

async fn read_stream_header(recv: &mut RecvStream) -> Result<(String, String)> {
    let secret_len = recv.read_u16().await.map_err(lost)? as usize;
    if secret_len == 0 || secret_len > MAX_SECRET_BYTES {
        return Err(lost("invalid tunnel secret length"));
    }
    let mut secret = vec![0u8; secret_len];
    recv.read_exact(&mut secret).await.map_err(lost)?;
    let target_len = recv.read_u16().await.map_err(lost)? as usize;
    if target_len == 0 || target_len > MAX_TARGET_BYTES {
        return Err(lost("invalid tunnel target length"));
    }
    let mut target = vec![0u8; target_len];
    recv.read_exact(&mut target).await.map_err(lost)?;
    let secret = String::from_utf8(secret).map_err(lost)?;
    let target = String::from_utf8(target).map_err(lost)?;
    if !valid_tunnel_target(&target) {
        return Err(lost("invalid proxy tunnel target"));
    }
    Ok((secret, target))
}

fn valid_tunnel_target(target: &str) -> bool {
    let Some((host, port)) = target.rsplit_once(':') else {
        return false;
    };
    if target.len() > MAX_TARGET_BYTES
        || !port.bytes().all(|b| b.is_ascii_digit())
        || !port.parse::<u16>().is_ok_and(|p| p != 0)
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

#[cfg(test)]
#[test]
fn tunnel_destinations_must_be_a_single_host_and_port() {
    for target in [
        "example.org",
        "host:0",
        "host:65536",
        "two names:443",
        "host\n:80",
        "https://example.org:443",
    ] {
        assert!(!valid_tunnel_target(target), "{target:?}");
    }
    for target in ["api2.cursor.sh:443", "127.0.0.1:80", "[::1]:8080"] {
        assert!(valid_tunnel_target(target), "{target}");
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b.iter()) {
        diff |= left ^ right;
    }
    diff == 0
}

async fn bind_at_port(relay: Option<&Relay>, key: &SecretKey, port: u16) -> Option<Endpoint> {
    let deadline = tokio::time::Instant::now() + PORT_TIMEOUT;
    loop {
        match bind_proxy_endpoint(relay, key.clone(), port).await {
            Ok(ep) => return Some(ep),
            Err(error) if tokio::time::Instant::now() >= deadline => {
                tracing::warn!(%error, port, "proxy tunnel UDP port is busy");
                return None;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

async fn bind_proxy_endpoint(relay: Option<&Relay>, key: SecretKey, port: u16) -> Result<Endpoint> {
    let mode = match relay {
        Some(relay) => {
            let mut config = RelayConfig::new(relay.url()?, None);
            if let Some(token) = &relay.token {
                config = config.with_auth_token(token.clone());
            }
            RelayMode::Custom([config].into_iter().collect())
        }
        None => RelayMode::Disabled,
    };
    Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(vec![PROXY_ALPN.to_vec()])
        .relay_mode(mode)
        .bind_addr(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
        .map_err(lost)?
        .bind()
        .await
        .map_err(lost)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn mock_connect_proxy(expected_auth: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut b = [0u8; 1];
                    while !req.ends_with(b"\r\n\r\n") {
                        if sock.read_exact(&mut b).await.is_err() {
                            return;
                        }
                        req.push(b[0]);
                    }
                    let text = String::from_utf8_lossy(&req);
                    if !text.contains(&format!("Proxy-Authorization: {expected_auth}")) {
                        let _ = sock
                            .write_all(b"HTTP/1.1 407 Proxy Auth Required\r\n\r\n")
                            .await;
                        return;
                    }
                    let target = text
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or_default()
                        .to_owned();
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let mut buf = [0u8; 64];
                    if let Ok(n) = sock.read(&mut buf).await {
                        let reply = format!("echo:{target}:{}", String::from_utf8_lossy(&buf[..n]));
                        let _ = sock.write_all(reply.as_bytes()).await;
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn proxy_ticket_round_trips_and_rejects_malformed_input() {
        let ticket = ProxyTicket {
            key: SecretKey::generate().public(),
            secret: "top-secret-token".into(),
            addresses: vec!["127.0.0.1:12345".parse().unwrap()],
            relay: Some(Relay {
                address: "https://relay.example".into(),
                token: None,
            }),
        };
        assert_eq!(ProxyTicket::parse(&ticket.encode()).unwrap(), ticket);
        assert!(ProxyTicket::parse("cursor-byok://pair?d=abc").is_err());
        assert!(ProxyTicket::parse("byok-tunnel://!!!").is_err());
    }

    #[tokio::test]
    async fn multiplexed_quic_streams_bridge_to_local_connect_proxy() {
        let mock_addr = mock_connect_proxy("Basic c2VjcmV0").await;
        let host = ProxyTunnelHost::start(
            None,
            &Identity::generate(),
            "my-secret".into(),
            mock_addr,
            "Basic c2VjcmV0".into(),
        )
        .await
        .unwrap();
        let ticket = host.ticket();
        let client = ProxyTunnelClient::bind(ticket).await.unwrap();

        let (mut s1, mut s2) = tokio::try_join!(
            client.open_stream("api2.cursor.sh:443"),
            client.open_stream("api.cursor.com:443"),
        )
        .unwrap();
        s1.write_all(b"hello-1").await.unwrap();
        s2.write_all(b"hello-2").await.unwrap();
        let (mut b1, mut b2) = (Vec::new(), Vec::new());
        s1.read_to_end(&mut b1).await.unwrap();
        s2.read_to_end(&mut b2).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&b1),
            "echo:api2.cursor.sh:443:hello-1"
        );
        assert_eq!(
            String::from_utf8_lossy(&b2),
            "echo:api.cursor.com:443:hello-2"
        );

        client.close().await;
        host.stop().await;
    }

    #[tokio::test]
    async fn wrong_secret_stream_is_rejected_and_closed() {
        let mock_addr = mock_connect_proxy("Basic c2VjcmV0").await;
        let host = ProxyTunnelHost::start(
            None,
            &Identity::generate(),
            "right-secret".into(),
            mock_addr,
            "Basic c2VjcmV0".into(),
        )
        .await
        .unwrap();
        let mut bad_ticket = host.ticket();
        bad_ticket.secret = "wrong-secret".into();
        let client = ProxyTunnelClient::bind(bad_ticket).await.unwrap();
        let mut stream = client.open_stream("api2.cursor.sh:443").await.unwrap();
        let _ = stream.write_all(b"probe").await;
        let mut out = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut out)).await;
        assert!(out.is_empty(), "unauthorized stream must receive no data");
        assert!(read.is_ok(), "unauthorized stream must be closed promptly");

        client.close().await;
        host.stop().await;
    }
}
