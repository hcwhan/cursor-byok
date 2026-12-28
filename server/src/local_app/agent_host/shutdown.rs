//! Stops the Agent Host daemon through its local IPC endpoint.

use std::{collections::HashSet, time::Duration};

use prost::Message;
use tokio_util::sync::CancellationToken;

use super::endpoint::{Endpoint, EndpointState};
use crate::{Error, Result};

/// The daemon answers busy when a conversation is mid-turn; stopping then
/// would interrupt the user's running agents, so the caller retries later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DaemonStop {
    Stopped,
    Busy,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct ShutdownRequest {
    #[prost(string, tag = "1")]
    pub reason: String,
    #[prost(bool, tag = "3")]
    pub only_if_no_running_work: bool,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct ShutdownResponse {
    #[prost(bool, tag = "1")]
    pub scheduled: bool,
}

pub(super) struct StopSummary {
    pub stopped: usize,
    pub busy: Vec<Endpoint>,
    pub errors: Vec<(Endpoint, String)>,
    pub cancelled: bool,
}

pub(super) async fn stop_idle_daemons(
    endpoints: &[Endpoint],
    skip: &HashSet<Endpoint>,
    cancel: &CancellationToken,
) -> StopSummary {
    let mut summary = StopSummary {
        stopped: 0,
        busy: Vec::new(),
        errors: Vec::new(),
        cancelled: false,
    };
    for endpoint in endpoints {
        if cancel.is_cancelled() {
            summary.cancelled = true;
            break;
        }
        if skip.contains(endpoint) {
            continue;
        }
        let result = tokio::select! {
            _ = cancel.cancelled() => None,
            result = tokio::time::timeout(Duration::from_secs(10), stop_idle_daemon(endpoint)) => Some(result),
        };
        let Some(result) = result else {
            summary.cancelled = true;
            break;
        };
        match result {
            Ok(Ok(DaemonStop::Stopped)) => summary.stopped += 1,
            Ok(Ok(DaemonStop::Busy)) => summary.busy.push(endpoint.clone()),
            Ok(Err(error)) => summary.errors.push((endpoint.clone(), error.to_string())),
            Err(_) => summary.errors.push((
                endpoint.clone(),
                "the Agent Host did not stop in time".into(),
            )),
        }
    }
    summary
}

pub(super) async fn stop_idle_daemon(endpoint: &Endpoint) -> Result<DaemonStop> {
    let connection = match endpoint.connect().await {
        Ok(connection) => connection,
        Err(error) => {
            return match endpoint.classify(&error) {
                EndpointState::Absent => Ok(DaemonStop::Stopped),
                EndpointState::Busy => Ok(DaemonStop::Busy),
                EndpointState::Other => Err(error.into()),
            };
        }
    };
    let (mut sender, connection) = hudsucker::hyper::client::conn::http2::handshake(
        hudsucker::hyper_util::rt::TokioExecutor::new(),
        hudsucker::hyper_util::rt::TokioIo::new(connection),
    )
    .await
    .map_err(|error| Error::Protocol(format!("connect to the Agent Host: {error}")))?;
    let task = tokio::spawn(connection);
    let shutdown = ShutdownRequest {
        reason: "Apply BYOK proxy environment".into(),
        // A conversation that is mid-turn makes the daemon answer busy. The
        // supervisor retries instead of interrupting the running agents.
        only_if_no_running_work: true,
    };
    let request =
        axum::http::Request::post("http://localhost/agent.v1.AgentHostService/ShutdownDaemon")
            .header("content-type", "application/proto")
            .header("connect-protocol-version", "1")
            .body(axum::body::Body::from(shutdown.encode_to_vec()))
            .expect("static shutdown request");
    let scheduled = tokio::time::timeout(Duration::from_secs(3), async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| Error::Protocol(format!("stop the Agent Host: {error}")))?;
        if !response.status().is_success() {
            return Ok::<bool, Error>(false);
        }
        let bytes = axum::body::to_bytes(axum::body::Body::new(response.into_body()), 1024)
            .await
            .map_err(|error| {
                Error::Protocol(format!("read the Agent Host shutdown reply: {error}"))
            })?;
        Ok(ShutdownResponse::decode(bytes)?.scheduled)
    })
    .await
    .map_err(|_| {
        Error::Config("the Agent Host did not answer the idle shutdown request".into())
    })??;
    task.abort();
    if !scheduled {
        return Ok(DaemonStop::Busy);
    }
    wait_for_exit(endpoint).await?;
    Ok(DaemonStop::Stopped)
}

async fn wait_for_exit(endpoint: &Endpoint) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while daemon_running(endpoint).await? {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<(), Error>(())
    })
    .await
    .map_err(|_| Error::Config("the Agent Host is still stopping; retrying next check".into()))??;
    Ok(())
}

async fn daemon_running(endpoint: &Endpoint) -> Result<bool> {
    match endpoint.connect().await {
        Ok(_) => Ok(true),
        Err(error) => match endpoint.classify(&error) {
            EndpointState::Absent => Ok(false),
            EndpointState::Busy => Ok(true),
            EndpointState::Other => Err(error.into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    use std::path::PathBuf;

    #[test]
    fn the_shutdown_request_carries_the_work_guard() {
        let request = ShutdownRequest {
            reason: "Apply BYOK proxy environment".into(),
            only_if_no_running_work: true,
        };
        let decoded = ShutdownRequest::decode(request.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, request);
    }

    #[tokio::test]
    async fn a_cancelled_guard_does_not_stop_daemons() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        #[cfg(unix)]
        let endpoint = Endpoint::Unix(std::path::PathBuf::from(
            "/tmp/cursor-byok-cancelled-guard.sock",
        ));
        #[cfg(windows)]
        let endpoint = Endpoint::Pipe(std::path::PathBuf::from(format!(
            r"\\.\pipe\cursor-byok-cancelled-guard-{}",
            uuid::Uuid::new_v4()
        )));
        let summary = stop_idle_daemons(&[endpoint], &HashSet::new(), &cancel).await;
        assert!(summary.cancelled);
        assert_eq!(summary.stopped, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_busy_daemon_is_not_replaced() {
        let dir = crate::store::testing::TestTempDir::new("agent-host");
        let path = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let router = axum::Router::new().route(
            "/agent.v1.AgentHostService/ShutdownDaemon",
            axum::routing::post(|body: axum::body::Bytes| async move {
                assert!(
                    ShutdownRequest::decode(body)
                        .unwrap()
                        .only_if_no_running_work
                );
                axum::http::StatusCode::PRECONDITION_FAILED
            }),
        );
        let daemon = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        assert_eq!(
            stop_idle_daemon(&Endpoint::Unix(path)).await.unwrap(),
            DaemonStop::Busy
        );
        daemon.abort();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_busy_daemon_over_a_named_pipe_is_not_replaced() {
        use hudsucker::hyper::{self, server::conn::http2, service::service_fn, Request, Response};
        use hudsucker::hyper_util::rt::{TokioExecutor, TokioIo};
        use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

        let pipe = PathBuf::from(format!(
            r"\\.\pipe\cursor-byok-daemon-test-{}",
            uuid::Uuid::new_v4()
        ));
        let server = ServerOptions::new()
            .pipe_mode(PipeMode::Byte)
            .create(&pipe)
            .unwrap();
        let daemon = tokio::spawn(async move {
            server.connect().await.unwrap();
            let service = service_fn(|request: Request<hyper::body::Incoming>| async move {
                assert_eq!(
                    request.uri().path(),
                    "/agent.v1.AgentHostService/ShutdownDaemon"
                );
                Ok::<_, std::convert::Infallible>(
                    Response::builder()
                        .status(400)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
            });
            let _ = http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(server), service)
                .await;
        });
        assert_eq!(
            stop_idle_daemon(&Endpoint::Pipe(pipe)).await.unwrap(),
            DaemonStop::Busy
        );
        daemon.abort();
    }
}
