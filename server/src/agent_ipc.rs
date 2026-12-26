//! Shared local IPC endpoint for Agent Host daemons.
use std::{io, path::PathBuf};

#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ClientOptions;
#[cfg(unix)]
use tokio::net::UnixStream;

#[cfg(windows)]
const PIPE_RETRY_WINDOW: Duration = Duration::from_secs(3);

/// A local endpoint that carries Connect RPCs to an Agent Host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Endpoint {
    #[cfg_attr(windows, allow(dead_code))]
    Unix(PathBuf),
    #[cfg_attr(unix, allow(dead_code))]
    Pipe(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EndpointState {
    Absent,
    #[cfg_attr(unix, allow(dead_code))]
    Busy,
    Other,
}

pub(crate) trait AsyncReadWrite: tokio::io::AsyncRead + tokio::io::AsyncWrite {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + ?Sized> AsyncReadWrite for T {}

impl Endpoint {
    pub(crate) fn display(&self) -> String {
        match self {
            Self::Unix(path) | Self::Pipe(path) => path.display().to_string(),
        }
    }

    pub(crate) async fn connect(&self) -> io::Result<Box<dyn AsyncReadWrite + Unpin + Send>> {
        match self {
            Self::Unix(path) => {
                #[cfg(unix)]
                {
                    Ok(Box::new(UnixStream::connect(path).await?))
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Unix socket endpoints require a Unix desktop; on Windows use a named pipe (\\\\.\\pipe\\<name>)",
                    ))
                }
            }
            Self::Pipe(path) => {
                #[cfg(windows)]
                {
                    let deadline = tokio::time::Instant::now() + PIPE_RETRY_WINDOW;
                    loop {
                        match ClientOptions::new().open(path) {
                            Ok(client) => return Ok(Box::new(client)),
                            Err(error)
                                if self.classify(&error) == EndpointState::Busy
                                    && tokio::time::Instant::now() < deadline =>
                            {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = path;
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "named pipe endpoints require Windows; on Unix use an absolute Unix socket path",
                    ))
                }
            }
        }
    }

    pub(crate) fn classify(&self, error: &io::Error) -> EndpointState {
        match self {
            Self::Unix(_) => {
                #[cfg(unix)]
                {
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) {
                        EndpointState::Absent
                    } else {
                        EndpointState::Other
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = error;
                    EndpointState::Other
                }
            }
            Self::Pipe(_) => {
                #[cfg(windows)]
                {
                    if error.kind() == io::ErrorKind::NotFound {
                        EndpointState::Absent
                    } else if error.raw_os_error()
                        == Some(windows_sys::Win32::Foundation::ERROR_PIPE_BUSY as i32)
                    {
                        EndpointState::Busy
                    } else {
                        EndpointState::Other
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = error;
                    EndpointState::Other
                }
            }
        }
    }
}
