//! Configures the local application proxy.
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use hudsucker::{
    certificate_authority::RcgenAuthority,
    hyper::{Request, Uri},
    rustls::crypto::aws_lc_rs,
    Body, HttpContext, HttpHandler, Proxy, RequestOrResponse,
};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

use parking_lot::RwLock;

use crate::{
    api::cursor::proxy::UPSTREAM_URL_HEADER, cursor::services::tab::is_tab_path, remote::presence,
    store::TabMode, Error, Result,
};

use super::ca::LoadedCa;

#[derive(Default)]
pub struct ProxyRuntime {
    url: Option<String>,
    port: Option<u16>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl ProxyRuntime {
    pub fn running(&self) -> bool {
        self.task.as_ref().is_some_and(|task| !task.is_finished())
    }
    pub fn url(&self) -> Option<String> {
        self.running().then(|| self.url.clone()).flatten()
    }
    pub fn port(&self) -> Option<u16> {
        if self.running() {
            self.port
        } else {
            None
        }
    }

    pub async fn start(
        &mut self,
        backend: SocketAddr,
        ca: LoadedCa,
        requested_port: u16,
        tab_mode: Arc<RwLock<TabMode>>,
        run_observed: Arc<AtomicBool>,
    ) -> Result<(String, u16)> {
        self.start_inner(
            backend,
            ca,
            requested_port,
            tab_mode,
            None,
            Some(run_observed),
        )
        .await
    }

    pub async fn start_ssh(
        &mut self,
        backend: SocketAddr,
        ca: LoadedCa,
        tab_mode: Arc<RwLock<TabMode>>,
        credential: axum::http::HeaderValue,
        requested_port: u16,
    ) -> Result<(String, u16)> {
        self.start_inner(
            backend,
            ca,
            requested_port,
            tab_mode,
            Some(credential),
            // A remote window's daemon is not this machine's daemon.
            None,
        )
        .await
    }

    async fn start_inner(
        &mut self,
        backend: SocketAddr,
        ca: LoadedCa,
        requested_port: u16,
        tab_mode: Arc<RwLock<TabMode>>,
        ssh_credential: Option<axum::http::HeaderValue>,
        run_observed: Option<Arc<AtomicBool>>,
    ) -> Result<(String, u16)> {
        if let Some(url) = self.url() {
            return Ok((url, self.port.unwrap_or_default()));
        }
        let listener = if ssh_credential.is_some() {
            TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, requested_port)).await?
        } else {
            bind_proxy_listener(requested_port).await?
        };
        let address = listener.local_addr()?;
        let (stop, done) = oneshot::channel();
        let authority = RcgenAuthority::new(ca.issuer, 1_000, aws_lc_rs::default_provider());
        let proxy = Proxy::builder()
            .with_listener(listener)
            .with_ca(authority)
            .with_rustls_connector(aws_lc_rs::default_provider())
            .with_http_handler(CursorRelay {
                backend,
                tab_mode,
                ssh_credential,
                authenticated_tunnel: false,
                run_observed,
            })
            .with_graceful_shutdown(async move {
                let _ = done.await;
            })
            .build()
            .map_err(|error| Error::Store(format!("build Cursor proxy: {error}")))?;
        self.stop = Some(stop);
        self.url = Some(format!("http://{address}"));
        self.port = Some(address.port());
        self.task = Some(tokio::spawn(async move {
            if let Err(error) = proxy.start().await {
                tracing::error!(%error, "Cursor proxy stopped unexpectedly");
            }
        }));
        Ok((self.url.clone().unwrap(), address.port()))
    }

    pub async fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        }
        self.url = None;
        self.port = None;
    }
}

async fn bind_proxy_listener(requested_port: u16) -> Result<TcpListener> {
    let requested = SocketAddr::from(([127, 0, 0, 1], requested_port));
    match TcpListener::bind(requested).await {
        Ok(listener) => Ok(listener),
        Err(error) if requested_port != 0 => {
            tracing::warn!(%requested, %error, "configured proxy port unavailable; selecting a random port");
            Ok(TcpListener::bind("127.0.0.1:0").await?)
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone)]
struct CursorRelay {
    backend: SocketAddr,
    tab_mode: Arc<RwLock<TabMode>>,
    ssh_credential: Option<axum::http::HeaderValue>,
    authenticated_tunnel: bool,
    /// Set when a turn goes over the daemon's HTTP/2 bidi `Run` path; the
    /// supervisor turns that into a prompt without this request waiting on it.
    run_observed: Option<Arc<AtomicBool>>,
}

impl HttpHandler for CursorRelay {
    async fn handle_request(
        &mut self,
        _ctx: &HttpContext,
        mut request: Request<Body>,
    ) -> RequestOrResponse {
        let original = request.uri().clone();
        let connect = request.method() == axum::http::Method::CONNECT;
        let host = original.host().unwrap_or_default();
        let host_allowed = if let Some(credential) = &self.ssh_credential {
            if !is_cursor_host(host) || original.port_u16().is_some_and(|port| port != 443) {
                return hudsucker::hyper::Response::builder()
                    .status(403)
                    .body(Body::empty())
                    .unwrap()
                    .into();
            }
            if connect
                && request
                    .headers_mut()
                    .remove(axum::http::header::PROXY_AUTHORIZATION)
                    .as_ref()
                    != Some(credential)
            {
                return hudsucker::hyper::Response::builder()
                    .status(407)
                    .header("proxy-authenticate", "Basic realm=\"BYOK SSH\"")
                    .body(Body::empty())
                    .unwrap()
                    .into();
            }
            if connect {
                // hudsucker moves this handler into the upgraded CONNECT stream and clones it for inner requests.
                self.authenticated_tunnel = true;
            }
            // An absolute https:// URL in a plaintext request is not an authenticated CONNECT tunnel.
            if !connect && (!self.authenticated_tunnel || original.scheme_str() != Some("https")) {
                return hudsucker::hyper::Response::builder()
                    .status(403)
                    .body(Body::empty())
                    .unwrap()
                    .into();
            }
            true
        } else {
            is_cursor_host(host)
        };
        let locally_routed = should_route_locally(original.path(), *self.tab_mode.read());
        if !connect && host_allowed && !locally_routed && is_daemon_http2_turn(original.path()) {
            warn_daemon_http2_turn(host);
            if let Some(run_observed) = &self.run_observed {
                run_observed.store(true, Ordering::Relaxed);
            }
        }
        if !connect && host_allowed && locally_routed {
            if let Ok(value) = original.to_string().parse() {
                request.headers_mut().insert(UPSTREAM_URL_HEADER, value);
            }
            let path = original
                .path_and_query()
                .map(|value| value.as_str())
                .unwrap_or("/");
            if let Ok(uri) = format!("http://{}{}", self.backend, path).parse::<Uri>() {
                *request.uri_mut() = uri;
            }
        }
        request.into()
    }

    async fn should_intercept_connect(
        &mut self,
        _ctx: &HttpContext,
        request: &Request<Body>,
    ) -> bool {
        request
            .uri()
            .authority()
            .is_some_and(|authority| is_cursor_host(authority.host()))
    }

    async fn should_intercept_tls(
        &mut self,
        _ctx: &HttpContext,
        hello: hudsucker::rustls::server::ClientHello<'_>,
    ) -> bool {
        hello.server_name().is_some_and(is_cursor_host)
    }
}

pub fn is_cursor_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "api.cursor.com" || host.ends_with(".cursor.sh")
}

fn is_local_path(path: &str) -> bool {
    matches!(
        path,
        "/agent.v1.AgentService/RunSSE"
            | "/aiserver.v1.BidiService/BidiAppend"
            | "/aiserver.v1.AiService/AvailableDocs"
            | "/aiserver.v1.DashboardService/GetEffectiveUserPlugins"
            | "/aiserver.v1.DashboardService/GetUserPrivacyMode"
            | "/agent.v1.AgentService/UpdateConversationMetadata"
            | "/aiserver.v1.AiService/GetServerConfig"
            | "/aiserver.v1.ServerConfigService/GetServerConfig"
            | "/aiserver.v1.AiService/AvailableModels"
            | "/agent.v1.AgentService/GetUsableModels"
            | "/aiserver.v1.AiService/GetUsableModels"
            | "/agent.v1.AgentService/GetDefaultModelForCli"
            | "/aiserver.v1.AiService/GetDefaultModelForCli"
            | "/aiserver.v1.AiService/GetDefaultModel"
            | "/aiserver.v1.AiService/GetDefaultModelNudgeData"
            | "/aiserver.v1.AuthService/GetEmail"
            | "/aiserver.v1.AuthService/GetUserMeta"
            | "/aiserver.v1.DashboardService/GetMe"
            | "/aiserver.v1.DashboardService/GetTeams"
            | "/aiserver.v1.DashboardService/GetUserProfile"
            | "/aiserver.v1.DashboardService/GetCurrentPeriodUsage"
            | "/aiserver.v1.DashboardService/GetUsageLimitStatusAndActiveGrants"
            | "/aiserver.v1.AiService/KnowledgeBaseAdd"
            | "/aiserver.v1.AiService/KnowledgeBaseList"
            | "/aiserver.v1.AiService/KnowledgeBaseUpdate"
            | "/aiserver.v1.AiService/KnowledgeBaseRemove"
            | "/aiserver.v1.AiService/WriteGitCommitMessage"
            | "/aiserver.v1.NetworkService/IsConnected"
            | "/aiserver.v1.AnalyticsService/BootstrapStatsig"
            | "/auth/full_stripe_profile"
            | "/auth/stripe_profile"
    )
}

/// Cursor's agent-host daemon streams turns with the HTTP/2 bidi `Run` RPC
/// unless it launches with `--http-compatibility http1.1`. The local backend
/// implements `RunSSE` and `BidiAppend`, so `Run` is relayed to Cursor upstream
/// and BYOK models cannot be served on that path.
const DAEMON_HTTP2_RUN_PATH: &str = "/agent.v1.AgentService/Run";
/// `Run` repeats for every turn, so the warning keeps one per window: visible
/// after a daemon restart, never a flood.
const DAEMON_HTTP2_TURN_LOG_INTERVAL: Duration = Duration::from_secs(600);

fn is_daemon_http2_turn(path: &str) -> bool {
    path == DAEMON_HTTP2_RUN_PATH
}

/// `u64::MAX` means the warning was never logged in this process.
fn daemon_http2_turn_is_due(last_logged_ms: u64, elapsed_ms: u64) -> bool {
    let interval_ms = DAEMON_HTTP2_TURN_LOG_INTERVAL.as_millis() as u64;
    last_logged_ms == u64::MAX || elapsed_ms.saturating_sub(last_logged_ms) >= interval_ms
}

fn warn_daemon_http2_turn(host: &str) {
    static CLOCK: OnceLock<Instant> = OnceLock::new();
    static LOGGED_AT_MS: AtomicU64 = AtomicU64::new(u64::MAX);
    let elapsed_ms = CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u64;
    let last_logged_ms = LOGGED_AT_MS.load(Ordering::Relaxed);
    if !daemon_http2_turn_is_due(last_logged_ms, elapsed_ms) {
        return;
    }
    if LOGGED_AT_MS
        .compare_exchange(
            last_logged_ms,
            elapsed_ms,
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    tracing::warn!(
        host,
        "agent-host-daemon streams turns over HTTP/2 bidi Run; BYOK routes RunSSE and BidiAppend only, so BYOK models cannot be served until the daemon launches with --http-compatibility http1.1"
    );
}

/// Cursor's remote control stays here while BYOK is in front of Cursor: handed
/// back to Cursor's own service, it is told it is not registered and stays away.
fn should_route_locally(path: &str, tab_mode: TabMode) -> bool {
    is_local_path(path)
        || (is_tab_path(path) && tab_mode != TabMode::Direct)
        || path.starts_with(presence::PATH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grok_build_uses_the_desktop_proxy_for_its_api_host() {
        assert!(is_cursor_host("api.cursor.com"));
        assert!(!is_cursor_host("api.cursor.com.example"));
        assert!(!is_cursor_host("cursor.com"));
    }

    #[test]
    fn cursor_remote_control_is_answered_here_whether_or_not_phones_are_let_in() {
        let path = "/aiserver.v1.RemoteAgentHostPresenceService/ConnectTarget";
        assert!(should_route_locally(path, TabMode::Direct));
    }

    /// Cursor answers over the body it opened the connection with, long after the response began.
    #[tokio::test]
    async fn a_remote_control_connection_carries_both_ways_at_once_over_http2() {
        for authenticated in [false, true] {
            for host in ["api2.cursor.sh", "api.cursor.com"] {
                round_trip_over_connect(host, authenticated).await;
            }
        }
    }

    async fn round_trip_over_connect(host: &'static str, authenticated: bool) {
        use axum::{routing::post, Router};
        use bytes::Bytes;
        use futures_util::StreamExt;
        use hudsucker::{
            hyper::{client::conn::http2, Method, StatusCode},
            hyper_util::rt::{TokioExecutor, TokioIo},
            rustls::{pki_types::ServerName, ClientConfig, RootCertStore},
        };
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = backend.local_addr().unwrap();
        let path = format!("{}ConnectTarget", presence::PATH);
        let echo = post(|request: axum::extract::Request| async {
            axum::body::Body::from_stream(request.into_body().into_data_stream())
        });
        let router = Router::new().route(&path, echo);
        tokio::spawn(async move { axum::serve(backend, router).await.unwrap() });

        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let certificate = params.self_signed(&key).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(certificate.der().clone()).unwrap();
        let ca = LoadedCa {
            issuer: Issuer::new(params, key),
        };
        let mut proxy = ProxyRuntime::default();
        let mode = Arc::new(RwLock::new(TabMode::Direct));
        let credential = axum::http::HeaderValue::from_static("Basic dXNlcjpwYXNz");
        let (_, port) = if authenticated {
            proxy
                .start_ssh(address, ca, mode, credential.clone(), 0)
                .await
        } else {
            proxy
                .start(address, ca, 0, mode, Arc::new(AtomicBool::new(false)))
                .await
        }
        .unwrap();
        let auth = if authenticated {
            "Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"
        } else {
            ""
        };

        let mut tunnel = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        tunnel
            .write_all(
                format!("CONNECT {host}:443 HTTP/1.1\r\nhost: {host}:443\r\n{auth}\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let mut greeting = Vec::new();
        while !greeting.ends_with(b"\r\n\r\n") {
            greeting.push(tunnel.read_u8().await.unwrap());
        }
        assert!(greeting.starts_with(b"HTTP/1.1 200"));
        let provider = Arc::new(aws_lc_rs::default_provider());
        let mut tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec()];
        let tls = tokio_rustls::TlsConnector::from(Arc::new(tls))
            .connect(ServerName::try_from(host).unwrap(), tunnel)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
        let (mut client, connection) = http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
        tokio::spawn(connection);

        let (say, said) = tokio::sync::mpsc::unbounded_channel::<Result<Bytes>>();
        let said = tokio_stream::wrappers::UnboundedReceiverStream::new(said);
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("https://{host}{path}"))
            .body(axum::body::Body::from_stream(said))
            .unwrap();
        let wait = std::time::Duration::from_secs(5);
        let response = tokio::time::timeout(wait, client.send_request(request))
            .await
            .expect("the response waited for the whole request")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut heard = axum::body::Body::new(response.into_body()).into_data_stream();
        for word in ["first", "second"] {
            say.send(Ok(word.into())).unwrap();
            let chunk = tokio::time::timeout(wait, heard.next()).await;
            assert_eq!(chunk.expect("held back").unwrap().unwrap(), word);
        }
        drop(say);
        let end = tokio::time::timeout(wait, heard.next()).await;
        assert!(end.unwrap().is_none_or(|rest| rest.unwrap().is_empty()));
        proxy.stop().await;
    }

    #[tokio::test]
    async fn the_ssh_agent_proxy_authenticates_connect_and_denies_non_grok_targets() {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = LoadedCa {
            issuer: rcgen::Issuer::new(params, key),
        };
        let mut proxy = ProxyRuntime::default();
        let (_, port) = proxy
            .start_ssh(
                "127.0.0.1:1".parse().unwrap(),
                ca,
                Arc::new(RwLock::new(TabMode::Direct)),
                axum::http::HeaderValue::from_static("Basic dXNlcjpwYXNz"),
                0,
            )
            .await
            .unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (target, auth, status) in [
            ("api2.cursor.sh:443", "", 407),
            (
                "example.com:443",
                "Proxy-Authorization: Basic dXNlcjpwYXNz\r\n",
                403,
            ),
            (
                "api2.cursor.sh:443",
                "Proxy-Authorization: Basic dXNlcjpwYXNz\r\n",
                200,
            ),
        ] {
            let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            client
                .write_all(
                    format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{auth}\r\n").as_bytes(),
                )
                .await
                .unwrap();
            let mut prefix = [0; 12];
            client.read_exact(&mut prefix).await.unwrap();
            assert_eq!(
                std::str::from_utf8(&prefix).unwrap(),
                format!("HTTP/1.1 {status}")
            );
        }
        let mut bypass = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        bypass.write_all(b"POST https://api2.cursor.sh/agent.v1.AgentService/GetUsableModels HTTP/1.1\r\nHost: api2.cursor.sh\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        let mut prefix = [0; 12];
        bypass.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"HTTP/1.1 403");
        drop(bypass);
        proxy.stop().await;
    }

    #[test]
    fn the_http2_bidi_turn_path_is_reported_as_unsupported() {
        assert!(is_daemon_http2_turn("/agent.v1.AgentService/Run"));
        assert!(!is_daemon_http2_turn("/agent.v1.AgentService/RunSSE"));
        assert!(!is_daemon_http2_turn("/aiserver.v1.BidiService/BidiAppend"));
    }

    #[test]
    fn the_http2_bidi_warning_is_rate_limited() {
        let interval = DAEMON_HTTP2_TURN_LOG_INTERVAL.as_millis() as u64;
        assert!(daemon_http2_turn_is_due(u64::MAX, 0), "never logged");
        assert!(!daemon_http2_turn_is_due(1_000, 1_000 + interval - 1));
        assert!(daemon_http2_turn_is_due(1_000, 1_000 + interval));
        assert!(daemon_http2_turn_is_due(1_000, 1_000 + interval + 5_000));
    }

    #[test]
    fn cursor_cli_transport_and_model_metadata_routes_stay_local() {
        for path in [
            "/aiserver.v1.AiService/GetServerConfig",
            "/aiserver.v1.ServerConfigService/GetServerConfig",
            "/agent.v1.AgentService/GetDefaultModelForCli",
            "/aiserver.v1.AiService/GetDefaultModelForCli",
            "/aiserver.v1.AiService/GetDefaultModel",
            "/aiserver.v1.AiService/GetDefaultModelNudgeData",
            "/aiserver.v1.AiService/AvailableDocs",
            "/aiserver.v1.DashboardService/GetEffectiveUserPlugins",
            "/aiserver.v1.DashboardService/GetUserPrivacyMode",
            "/aiserver.v1.AuthService/GetUserMeta",
            "/agent.v1.AgentService/UpdateConversationMetadata",
            "/auth/full_stripe_profile",
            "/auth/stripe_profile",
        ] {
            assert!(is_local_path(path), "{path} must not reach Cursor upstream");
        }
    }
}
