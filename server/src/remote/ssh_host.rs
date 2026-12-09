//! Calls a configured SSH Agent Host over its locally forwarded Unix socket.
use std::{collections::BTreeSet, path::PathBuf, pin::Pin, time::Duration};

#[cfg(unix)]
use std::collections::HashMap;

use bytes::{Buf, BytesMut};
use futures_util::{Stream, StreamExt};
use prost::Message;
use serde::Deserialize;

use crate::{cursor::protocol::connect, Error, Result};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SshHost {
    pub host: String,
    pub socket: PathBuf,
    pub workspaces: Vec<String>,
}

pub(super) type Events<M> = Pin<Box<dyn Stream<Item = Result<M>> + Send>>;

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Clients {
    #[cfg(unix)]
    sockets: parking_lot::Mutex<HashMap<PathBuf, reqwest::Client>>,
}

impl Clients {
    pub fn retain(&self, hosts: &BTreeSet<SshHost>) {
        #[cfg(unix)]
        self.sockets
            .lock()
            .retain(|socket, _| hosts.iter().any(|host| host.socket == *socket));
        #[cfg(not(unix))]
        let _ = hosts;
    }

    #[cfg(unix)]
    fn client(&self, host: &SshHost) -> Result<reqwest::Client> {
        let mut sockets = self.sockets.lock();
        if let Some(client) = sockets.get(&host.socket) {
            return Ok(client.clone());
        }
        let client = reqwest::Client::builder()
            .unix_socket(host.socket.as_path())
            .http2_prior_knowledge()
            // An attached conversation need not produce events while idle.
            .http2_keep_alive_interval(Duration::from_secs(15))
            .http2_keep_alive_timeout(Duration::from_secs(5))
            .http2_keep_alive_while_idle(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .build()?;
        sockets.insert(host.socket.clone(), client.clone());
        Ok(client)
    }

    #[cfg(not(unix))]
    fn client(&self, _host: &SshHost) -> Result<reqwest::Client> {
        Err(Error::Config(
            "forwarded SSH Agent Host sockets require a Unix desktop".into(),
        ))
    }

    pub async fn call<Q: Message, A: Message + Default>(
        &self,
        host: &SshHost,
        method: &str,
        request: &Q,
    ) -> Result<A> {
        let response = self
            .client(host)?
            .post(format!(
                "http://localhost/agent.v1.AgentHostService/{method}"
            ))
            .header("content-type", "application/proto")
            .header("connect-protocol-version", "1")
            .timeout(Duration::from_secs(10))
            .body(request.encode_to_vec())
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(Error::Provider(format!(
                "SSH Agent Host {method}: HTTP {}",
                response.status()
            )));
        }
        Ok(A::decode(response.bytes().await?)?)
    }

    pub fn stream<Q: Message, A: Message + Default + Send + 'static>(
        &self,
        host: &SshHost,
        method: &str,
        request: &Q,
    ) -> Result<Events<A>> {
        let request = self
            .client(host)?
            .post(format!(
                "http://localhost/agent.v1.AgentHostService/{method}"
            ))
            .header("content-type", "application/connect+proto")
            .header("connect-protocol-version", "1")
            .body(connect::encode_message(request)?);
        Ok(Box::pin(async_stream::try_stream! {
            let response = tokio::time::timeout(Duration::from_secs(10), request.send()).await.map_err(|_| Error::Protocol("SSH Agent Host did not open the event stream".into()))??;
            if !response.status().is_success() {
                Err(Error::Provider(format!("SSH Agent Host stream: HTTP {}", response.status())))?;
            }
            let mut input = response.bytes_stream();
            let mut bytes = BytesMut::new();
            let mut received_frame = false;
            let mut deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
            loop {
                // Before the first event or during a partial frame, PING alone
                // cannot tell us whether this particular response is stuck.
                let chunk = if !received_frame || !bytes.is_empty() {
                    tokio::time::timeout_at(deadline, input.next()).await.map_err(|_| {
                        Error::Protocol("SSH Agent Host event stream read timed out".into())
                    })?
                } else {
                    input.next().await
                };
                let Some(chunk) = chunk else { break };
                let chunk = chunk?;
                if !chunk.is_empty() {
                    deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
                    bytes.extend_from_slice(&chunk);
                }
                while bytes.len() >= 5 {
                    let flags = bytes[0];
                    let len = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
                    if len > 64 * 1024 * 1024 {
                        Err(Error::Protocol("SSH Agent Host frame exceeds 64 MiB".into()))?;
                    }
                    if bytes.len() < 5 + len { break; }
                    bytes.advance(5);
                    let payload = bytes.split_to(len).freeze();
                    if flags == connect::END_STREAM_FLAG {
                        let end: serde_json::Value = serde_json::from_slice(&payload)?;
                        if let Some(error) = end.get("error") { Err(Error::Protocol(format!("SSH Agent Host stream ended: {error}")))?; }
                        return;
                    }
                    if flags != 0 { Err(Error::Protocol("SSH Agent Host sent an unsupported frame encoding".into()))?; }
                    received_frame = true;
                    yield A::decode(payload)?;
                }
            }
            Err(Error::Protocol("SSH Agent Host stream closed without a terminal frame".into()))?;
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::{body::Body, routing::post, serve::ListenerExt, Router};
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
