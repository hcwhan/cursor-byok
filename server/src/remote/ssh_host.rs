//! Calls a configured SSH Agent Host over its locally forwarded Unix socket.
use std::{path::PathBuf, pin::Pin, time::Duration};

use bytes::{Buf, BytesMut};
use futures_util::{Stream, StreamExt};
use prost::Message;
use serde::Deserialize;

use crate::{cursor::protocol::connect, Error, Result};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(super) struct SshHost {
    pub host: String,
    pub socket: PathBuf,
    pub workspaces: Vec<String>,
}

pub(super) type Events<M> = Pin<Box<dyn Stream<Item = Result<M>> + Send>>;

impl SshHost {
    #[cfg(unix)]
    fn client(&self) -> Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .unix_socket(self.socket.as_path())
            .http2_prior_knowledge()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .build()?)
    }

    #[cfg(not(unix))]
    fn client(&self) -> Result<reqwest::Client> {
        Err(Error::Config(
            "forwarded SSH Agent Host sockets require a Unix desktop".into(),
        ))
    }

    pub async fn call<Q: Message, A: Message + Default>(
        &self,
        method: &str,
        request: &Q,
    ) -> Result<A> {
        let response = self
            .client()?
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
        method: &str,
        request: &Q,
    ) -> Result<Events<A>> {
        let request = self
            .client()?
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
            while let Some(chunk) = input.next().await {
                bytes.extend_from_slice(&chunk?);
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
                    yield A::decode(payload)?;
                }
            }
            Err(Error::Protocol("SSH Agent Host stream closed without a terminal frame".into()))?;
        }))
    }
}
