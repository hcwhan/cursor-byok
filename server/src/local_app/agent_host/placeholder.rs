//! Holds a placeholder Agent Host endpoint so a window cannot attach a real daemon.

use std::{io, time::Duration};

use hudsucker::hyper::{self, server::conn::http2, service::service_fn, Request, Response};
use hudsucker::hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::{sync::watch, task::JoinHandle};

use super::endpoint::Endpoint;

pub(super) struct Placeholder {
    endpoint: Endpoint,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Placeholder {
    pub(super) async fn start(endpoint: Endpoint) -> io::Result<Self> {
        let (shutdown, receiver) = watch::channel(false);
        let task = start_task(endpoint.clone(), receiver).await?;
        Ok(Self {
            endpoint,
            shutdown,
            task,
        })
    }

    pub(super) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    pub(super) async fn stop(mut self) -> io::Result<()> {
        let _ = self.shutdown.send(true);
        if tokio::time::timeout(Duration::from_secs(1), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the Agent Host placeholder did not stop in time",
            ));
        }
        cleanup(self.endpoint.clone()).await
    }
}

impl Drop for Placeholder {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self.shutdown.send(true);
        cleanup_sync(&self.endpoint);
    }
}

async fn serve<S>(stream: S, mut shutdown: watch::Receiver<bool>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(|_request: Request<hyper::body::Incoming>| async {
        Ok::<_, std::convert::Infallible>(
            Response::builder()
                .status(404)
                .body(axum::body::Body::empty())
                .expect("static placeholder response"),
        )
    });
    let connection =
        http2::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(stream), service);
    tokio::select! {
        _ = connection => {}
        _ = shutdown.changed() => {}
    }
}

#[cfg(windows)]
async fn start_task(
    endpoint: Endpoint,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<JoinHandle<()>> {
    use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

    let Endpoint::Pipe(pipe) = endpoint else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the Agent Host placeholder requires a Windows named pipe",
        ));
    };
    let mut server = ServerOptions::new()
        .pipe_mode(PipeMode::Byte)
        .create(&pipe)?;
    Ok(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                result = server.connect() => {
                    if result.is_err() {
                        break;
                    }
                }
            }
            let connected = server;
            server = match ServerOptions::new().pipe_mode(PipeMode::Byte).create(&pipe) {
                Ok(server) => server,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        pipe = %pipe.display(),
                        "could not accept another Agent Host pipe client"
                    );
                    break;
                }
            };
            let shutdown = shutdown.clone();
            tokio::spawn(serve(connected, shutdown));
        }
    }))
}

#[cfg(unix)]
async fn start_task(
    endpoint: Endpoint,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<JoinHandle<()>> {
    let Endpoint::Unix(socket) = endpoint else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the Agent Host placeholder requires a Unix socket",
        ));
    };
    match tokio::time::timeout(
        Duration::from_millis(200),
        tokio::net::UnixStream::connect(&socket),
    )
    .await
    {
        Ok(Ok(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "the Agent Host is still listening",
            ));
        }
        Ok(Err(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the Agent Host socket did not answer",
            ));
        }
    }
    if std::fs::symlink_metadata(&socket).is_ok() {
        if !is_socket(&socket) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the Agent Host socket path is not a socket",
            ));
        }
        std::fs::remove_file(&socket)?;
    }
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let listener = tokio::net::UnixListener::from_std(listener)?;
    Ok(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                result = listener.accept() => {
                    match result {
                        Ok((stream, _)) => {
                            let shutdown = shutdown.clone();
                            tokio::spawn(serve(stream, shutdown));
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not accept an Agent Host socket client");
                            break;
                        }
                    }
                }
            }
        }
    }))
}

#[cfg(unix)]
fn is_socket(path: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;

    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
}

#[cfg(unix)]
async fn cleanup(endpoint: Endpoint) -> io::Result<()> {
    let Endpoint::Unix(socket) = endpoint else {
        return Ok(());
    };
    if tokio::net::UnixStream::connect(&socket).await.is_err() && is_socket(&socket) {
        std::fs::remove_file(socket)?;
    }
    Ok(())
}

#[cfg(unix)]
fn cleanup_sync(endpoint: &Endpoint) {
    let Endpoint::Unix(socket) = endpoint else {
        return;
    };
    if std::os::unix::net::UnixStream::connect(socket).is_err() && is_socket(socket) {
        let _ = std::fs::remove_file(socket);
    }
}

#[cfg(windows)]
fn cleanup_sync(_endpoint: &Endpoint) {}

#[cfg(windows)]
async fn cleanup(_endpoint: Endpoint) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    use std::path::PathBuf;

    #[cfg(windows)]
    #[tokio::test]
    async fn the_placeholder_answers_the_daemon_probe_with_404() {
        use hudsucker::hyper::Request;
        use hudsucker::hyper_util::rt::{TokioExecutor, TokioIo};

        let pipe = PathBuf::from(format!(
            r"\\.\pipe\cursor-byok-test-{}",
            uuid::Uuid::new_v4()
        ));
        let (_shutdown, _receiver) = watch::channel(false);
        let placeholder = Placeholder::start(Endpoint::Pipe(pipe.clone()))
            .await
            .unwrap();
        let client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&pipe)
            .unwrap();
        let (mut sender, connection) = tokio::time::timeout(
            Duration::from_secs(2),
            hudsucker::hyper::client::conn::http2::handshake(
                TokioExecutor::new(),
                TokioIo::new(client),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::spawn(connection);
        let request = Request::builder()
            .uri("http://localhost/agent.v1.AgentHostService/GetDaemonInfo")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), sender.send_request(request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), 404);
        placeholder.stop().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_unix_placeholder_answers_the_daemon_probe_with_404() {
        use hudsucker::hyper::Request;
        use hudsucker::hyper_util::rt::{TokioExecutor, TokioIo};

        let dir = crate::store::testing::TestTempDir::new("agent-host");
        let socket = dir.path().join("daemon.sock");
        let (_shutdown, _receiver) = watch::channel(false);
        let placeholder = Placeholder::start(Endpoint::Unix(socket.clone()))
            .await
            .unwrap();
        let client = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let (mut sender, connection) = tokio::time::timeout(
            Duration::from_secs(2),
            hudsucker::hyper::client::conn::http2::handshake(
                TokioExecutor::new(),
                TokioIo::new(client),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::spawn(connection);
        let request = Request::builder()
            .uri("http://localhost/agent.v1.AgentHostService/GetDaemonInfo")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), sender.send_request(request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), 404);
        drop(sender);
        placeholder.stop().await.unwrap();
        assert!(!socket.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_non_socket_file_is_not_removed() {
        let dir = crate::store::testing::TestTempDir::new("agent-host");
        let path = dir.path().join("daemon.sock");
        std::fs::write(&path, b"not a socket").unwrap();
        assert!(!is_socket(&path));
        let endpoint = Endpoint::Unix(path.clone());
        assert!(Placeholder::start(endpoint).await.is_err());
        assert!(path.exists());
    }
}
