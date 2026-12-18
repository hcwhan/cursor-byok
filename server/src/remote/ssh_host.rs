//! Calls a configured SSH Agent Host over a local IPC endpoint.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use axum::body::Body;
use bytes::{Buf, Bytes, BytesMut};
use futures_util::Stream;
use http_body_util::BodyExt;
use hudsucker::{
    hyper::{body::Incoming, client::conn::http2, Request, Response},
    hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer},
};
use prost::Message;
use serde::Deserialize;

use crate::{agent_ipc::Endpoint, cursor::protocol::connect, Error, Result};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SshHost {
    pub host: String,
    pub socket: PathBuf,
    pub workspaces: Vec<String>,
}

impl SshHost {
    pub(super) fn endpoint(&self) -> Result<Endpoint> {
        Endpoint::parse(&self.socket.to_string_lossy())
    }
}

pub(super) type Events<M> = Pin<Box<dyn Stream<Item = Result<M>> + Send>>;

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_STREAM_FRAME_BYTES: usize = 64 * 1024 * 1024;

type Sender = http2::SendRequest<Body>;

#[derive(Clone, Default)]
pub(super) struct Clients {
    connections: Arc<parking_lot::Mutex<HashMap<Endpoint, Sender>>>,
}

impl Clients {
    pub fn retain(&self, hosts: &BTreeSet<SshHost>) {
        let endpoints: HashSet<Endpoint> = hosts
            .iter()
            .filter_map(|host| host.endpoint().ok())
            .collect();
        self.connections
            .lock()
            .retain(|endpoint, _| endpoints.contains(endpoint));
    }

    async fn sender(&self, endpoint: &Endpoint) -> Result<Sender> {
        let cached = self.connections.lock().get(endpoint).cloned();
        if let Some(sender) = cached {
            return Ok(sender);
        }
        let stream = endpoint.connect().await.map_err(|error| {
            Error::Protocol(format!(
                "connect to SSH Agent Host {}: {error}",
                endpoint.display()
            ))
        })?;
        let mut builder = http2::Builder::new(TokioExecutor::new());
        builder
            .timer(TokioTimer::new())
            .keep_alive_interval(Duration::from_secs(15))
            .keep_alive_timeout(Duration::from_secs(5))
            .keep_alive_while_idle(true);
        let (sender, connection) =
            builder
                .handshake(TokioIo::new(stream))
                .await
                .map_err(|error| {
                    Error::Protocol(format!(
                        "HTTP/2 handshake with SSH Agent Host {}: {error}",
                        endpoint.display()
                    ))
                })?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        self.connections
            .lock()
            .insert(endpoint.clone(), sender.clone());
        Ok(sender)
    }

    async fn send_request(
        &self,
        endpoint: &Endpoint,
        request: Request<Body>,
    ) -> Result<Response<Incoming>> {
        let mut sender = self.sender(endpoint).await?;
        match sender.send_request(request).await {
            Ok(response) => Ok(response),
            Err(error) => {
                self.connections.lock().remove(endpoint);
                Err(Error::Protocol(format!(
                    "SSH Agent Host {}: {error}",
                    endpoint.display()
                )))
            }
        }
    }

    pub async fn call<Q: Message, A: Message + Default>(
        &self,
        host: &SshHost,
        method: &str,
        request: &Q,
    ) -> Result<A> {
        self.call_with_timeout(host, method, request, REQUEST_TIMEOUT)
            .await
    }

    async fn call_with_timeout<Q: Message, A: Message + Default>(
        &self,
        host: &SshHost,
        method: &str,
        request: &Q,
        timeout: Duration,
    ) -> Result<A> {
        let endpoint = host.endpoint()?;
        let body = request.encode_to_vec();
        let method = method.to_owned();
        tokio::time::timeout(timeout, async {
            let response = self
                .send_request(&endpoint, unary_request(&method, &body))
                .await?;
            if !response.status().is_success() {
                return Err(Error::Provider(format!(
                    "SSH Agent Host {method}: HTTP {}",
                    response.status()
                )));
            }
            let bytes = axum::body::to_bytes(
                axum::body::Body::new(response.into_body()),
                MAX_RESPONSE_BYTES,
            )
            .await
            .map_err(|error| {
                Error::Provider(format!("SSH Agent Host {method}: read response: {error}"))
            })?;
            Ok(A::decode(bytes)?)
        })
        .await
        .map_err(|_| {
            Error::Protocol(format!(
                "SSH Agent Host {method} did not answer within {} seconds",
                timeout.as_secs_f32()
            ))
        })?
    }

    pub fn stream<Q: Message, A: Message + Default + Send + 'static>(
        &self,
        host: &SshHost,
        method: &str,
        request: &Q,
    ) -> Result<Events<A>> {
        let endpoint = host.endpoint()?;
        let body = connect::encode_message(request)?;
        let method = method.to_owned();
        let clients = self.clone();
        Ok(Box::pin(async_stream::try_stream! {
            let response = tokio::time::timeout(
                REQUEST_TIMEOUT,
                clients.send_request(&endpoint, streaming_request(&method, body)),
            )
            .await
            .map_err(|_| Error::Protocol("SSH Agent Host did not open the event stream".into()))??;
            if !response.status().is_success() {
                Err(Error::Provider(format!(
                    "SSH Agent Host stream: HTTP {}",
                    response.status()
                )))?;
            }
            let mut input = response.into_body();
            let mut bytes = BytesMut::new();
            let mut received_frame = false;
            let mut deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
            loop {
                let next = input.frame();
                // Before the first event or during a partial frame, PING alone
                // cannot tell us whether this particular response is stuck.
                let frame = if !received_frame || !bytes.is_empty() {
                    tokio::time::timeout_at(deadline, next).await.map_err(|_| {
                        Error::Protocol("SSH Agent Host event stream read timed out".into())
                    })?
                } else {
                    next.await
                };
                let Some(frame) = frame else { break };
                let frame = frame.map_err(|error| {
                    Error::Protocol(format!("SSH Agent Host event stream read failed: {error}"))
                })?;
                let Ok(chunk) = frame.into_data() else { continue };
                if !chunk.is_empty() {
                    deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
                    bytes.extend_from_slice(&chunk);
                }
                while bytes.len() >= 5 {
                    let flags = bytes[0];
                    let len = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
                    if len > MAX_STREAM_FRAME_BYTES {
                        Err(Error::Protocol("SSH Agent Host frame exceeds 64 MiB".into()))?;
                    }
                    if bytes.len() < 5 + len { break; }
                    bytes.advance(5);
                    let payload = bytes.split_to(len).freeze();
                    if flags == connect::END_STREAM_FLAG {
                        let end: serde_json::Value = serde_json::from_slice(&payload)?;
                        if let Some(error) = end.get("error") {
                            Err(Error::Protocol(format!("SSH Agent Host stream ended: {error}")))?;
                        }
                        return;
                    }
                    if flags != 0 {
                        Err(Error::Protocol("SSH Agent Host sent an unsupported frame encoding".into()))?;
                    }
                    received_frame = true;
                    yield A::decode(payload)?;
                }
            }
            Err(Error::Protocol("SSH Agent Host stream closed without a terminal frame".into()))?;
        }))
    }
}

fn unary_request(method: &str, body: &[u8]) -> Request<Body> {
    Request::post(format!(
        "http://localhost/agent.v1.AgentHostService/{method}"
    ))
    .header("content-type", "application/proto")
    .header("connect-protocol-version", "1")
    .body(Body::from(body.to_vec()))
    .expect("static SSH Agent Host request")
}

fn streaming_request(method: &str, body: Bytes) -> Request<Body> {
    Request::post(format!(
        "http://localhost/agent.v1.AgentHostService/{method}"
    ))
    .header("content-type", "application/connect+proto")
    .header("connect-protocol-version", "1")
    .body(Body::from(body))
    .expect("static SSH Agent Host stream request")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::protocol::connect;
    use axum::{body::Body, routing::post, Router};
    use futures_util::StreamExt;

    #[cfg(unix)]
    mod unix {
        use super::*;
        use axum::serve::ListenerExt;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        fn host(directory: &tempfile::TempDir) -> (SshHost, tokio::net::UnixListener) {
            let socket = directory.path().join("agent.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            (
                SshHost {
                    host: "box".into(),
                    socket,
                    workspaces: vec![],
                },
                listener,
            )
        }

        #[tokio::test]
        async fn unary_calls_to_the_same_socket_reuse_the_connection() {
            let directory = tempfile::tempdir().unwrap();
            let (host, listener) = host(&directory);
            let accepted = Arc::new(AtomicUsize::new(0));
            let count = accepted.clone();
            let listener = listener.tap_io(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
            });
            let router = Router::new().fallback(post(|| async { Body::empty() }));
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let clients = Clients::default();
            for host in [&host, &host.clone(), &host] {
                clients
                    .call::<_, ()>(host, "ListSessions", &())
                    .await
                    .unwrap();
            }
            assert_eq!(accepted.load(Ordering::Relaxed), 1);
            server.abort();
        }

        #[tokio::test]
        async fn response_headers_without_an_initial_event_do_not_hold_the_stream_open() {
            let directory = tempfile::tempdir().unwrap();
            let (host, listener) = host(&directory);
            let router = Router::new().fallback(post(|| async {
                Body::from_stream(futures_util::stream::pending::<
                    std::result::Result<bytes::Bytes, std::convert::Infallible>,
                >())
            }));
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let clients = Clients::default();
            let mut events = clients
                .stream::<_, ()>(&host, "AttachSession", &())
                .unwrap();
            let error = tokio::time::timeout(Duration::from_secs(7), events.next())
                .await
                .expect("silent response body never timed out")
                .unwrap()
                .unwrap_err();
            assert!(error.to_string().contains("event stream read timed out"));
            assert!(events.next().await.is_none());
            server.abort();
        }
    }

    #[tokio::test]
    async fn tcp_endpoint_calls_reach_the_configured_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().fallback(post(|| async { Body::empty() }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let host = SshHost {
            host: "box".into(),
            socket: PathBuf::from(format!("tcp://{address}")),
            workspaces: vec![],
        };
        let clients = Clients::default();
        clients
            .call::<_, ()>(&host, "ListSessions", &())
            .await
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn tcp_endpoint_streams_connect_frames() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().fallback(post(|| async {
            let mut body = connect::encode_message(&()).unwrap().to_vec();
            body.extend_from_slice(&connect::encode_end_stream());
            Body::from(body)
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let host = SshHost {
            host: "box".into(),
            socket: PathBuf::from(format!("tcp://{address}")),
            workspaces: vec![],
        };
        let clients = Clients::default();
        let mut events = clients
            .stream::<_, ()>(&host, "AttachSession", &())
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first, ());
        assert!(events.next().await.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn unary_call_times_out_when_the_host_does_not_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router =
            Router::new().fallback(post(|| async { std::future::pending::<Body>().await }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let host = SshHost {
            host: "box".into(),
            socket: PathBuf::from(format!("tcp://{address}")),
            workspaces: vec![],
        };
        let clients = Clients::default();
        let error = clients
            .call_with_timeout::<_, ()>(&host, "ListSessions", &(), Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("did not answer within"));
        server.abort();
    }

    #[tokio::test]
    async fn failed_unary_call_is_not_replayed() {
        use hudsucker::hyper::{self, server::conn::http2 as server_http2, service::service_fn};
        use hudsucker::hyper_util::rt::{TokioExecutor, TokioIo};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(stream) => stream,
                    Err(_) => break,
                };
                count.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let service =
                        service_fn(|_request: hyper::Request<hyper::body::Incoming>| async {
                            Err::<hyper::Response<Body>, std::io::Error>(std::io::Error::new(
                                std::io::ErrorKind::ConnectionReset,
                                "close before response",
                            ))
                        });
                    let _ = server_http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        let host = SshHost {
            host: "box".into(),
            socket: PathBuf::from(format!("tcp://{address}")),
            workspaces: vec![],
        };
        let clients = Clients::default();
        let error = clients
            .call::<_, ()>(&host, "ListSessions", &())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("SSH Agent Host"));
        assert_eq!(accepted.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn named_pipe_endpoint_calls_reach_the_pipe() {
        use hudsucker::hyper::{
            self, server::conn::http2 as server_http2, service::service_fn, Request, Response,
        };
        use hudsucker::hyper_util::rt::{TokioExecutor, TokioIo};
        use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

        let pipe = PathBuf::from(format!(
            r"\\.\pipe\cursor-byok-ssh-test-{}",
            uuid::Uuid::new_v4()
        ));
        let server = ServerOptions::new()
            .pipe_mode(PipeMode::Byte)
            .create(&pipe)
            .unwrap();
        let task = tokio::spawn(async move {
            server.connect().await.unwrap();
            let service = service_fn(|_request: Request<hyper::body::Incoming>| async {
                Ok::<_, std::convert::Infallible>(
                    Response::builder().status(200).body(Body::empty()).unwrap(),
                )
            });
            let _ = server_http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(server), service)
                .await;
        });
        let host = SshHost {
            host: "box".into(),
            socket: pipe,
            workspaces: vec![],
        };
        let clients = Clients::default();
        clients
            .call::<_, ()>(&host, "ListSessions", &())
            .await
            .unwrap();
        task.abort();
    }
}
