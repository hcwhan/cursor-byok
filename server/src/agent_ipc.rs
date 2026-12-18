//! Shared local IPC endpoint for Agent Host daemons and forwarded SSH hosts.
use std::{io, net::SocketAddr, path::PathBuf, time::Duration};

use crate::{Error, Result};

#[cfg(windows)]
use tokio::net::windows::named_pipe::ClientOptions;
#[cfg(unix)]
use tokio::net::UnixStream;

const PIPE_PREFIX: &str = r"\\.\pipe\";
const PIPE_SLASH_PREFIX: &str = "//./pipe/";
const TCP_PREFIX: &str = "tcp://";
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(windows)]
const PIPE_RETRY_WINDOW: Duration = Duration::from_secs(3);

/// A local endpoint that carries Connect RPCs to an Agent Host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Endpoint {
    Unix(PathBuf),
    Pipe(PathBuf),
    Tcp(SocketAddr),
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
    /// Parses a socket path, a Windows named pipe, or a loopback `tcp://` address.
    pub(crate) fn parse(spec: &str) -> Result<Self> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err(Error::Config(
                "Agent Host socket is empty; expected an absolute path, \\\\.\\pipe\\<name>, or tcp://127.0.0.1:<port>".into(),
            ));
        }
        if let Some(rest) = spec.strip_prefix(TCP_PREFIX) {
            let address = rest.parse::<SocketAddr>().map_err(|_| {
                Error::Config(format!(
                    "invalid Agent Host tcp endpoint `{spec}`; expected tcp://127.0.0.1:<port> or tcp://[::1]:<port>"
                ))
            })?;
            if !address.ip().is_loopback() {
                return Err(Error::Config(format!(
                    "Agent Host tcp endpoint `{spec}` must be loopback (127.0.0.1 or [::1])"
                )));
            }
            return Ok(Self::Tcp(address));
        }
        let lower = spec.to_ascii_lowercase();
        let pipe_name = if lower.starts_with(PIPE_PREFIX) {
            Some(&spec[PIPE_PREFIX.len()..])
        } else if lower.starts_with(PIPE_SLASH_PREFIX) {
            Some(&spec[PIPE_SLASH_PREFIX.len()..])
        } else {
            None
        };
        if let Some(name) = pipe_name {
            if name.is_empty() || name.contains('\\') {
                return Err(Error::Config(format!(
                    "invalid Agent Host named pipe `{spec}`; expected \\\\.\\pipe\\<name>"
                )));
            }
            if !cfg!(windows) {
                return Err(Error::Config(format!(
                    "named pipe endpoint `{spec}` requires Windows; on this Unix desktop use an absolute Unix socket path or tcp://127.0.0.1:<port>"
                )));
            }
            return Ok(Self::Pipe(PathBuf::from(format!("{PIPE_PREFIX}{name}"))));
        }
        let path = PathBuf::from(spec);
        if path.is_absolute() {
            if !cfg!(unix) {
                return Err(Error::Config(format!(
                    "Unix socket endpoint `{spec}` requires a Unix desktop; on Windows use a named pipe (\\\\.\\pipe\\<name>) or tcp://127.0.0.1:<port>"
                )));
            }
            return Ok(Self::Unix(path));
        }
        Err(Error::Config(format!(
            "Agent Host socket `{spec}` must be an absolute path, a named pipe (\\\\.\\pipe\\<name>), or tcp://127.0.0.1:<port>"
        )))
    }

    pub(crate) fn display(&self) -> String {
        match self {
            Self::Unix(path) | Self::Pipe(path) => path.display().to_string(),
            Self::Tcp(address) => format!("tcp://{address}"),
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
                        "Unix socket endpoints require a Unix desktop; on Windows use a named pipe (\\\\.\\pipe\\<name>) or tcp://127.0.0.1:<port>",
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
                        "named pipe endpoints require Windows; on Unix use an absolute Unix socket path or tcp://127.0.0.1:<port>",
                    ))
                }
            }
            Self::Tcp(address) => {
                match tokio::time::timeout(
                    TCP_CONNECT_TIMEOUT,
                    tokio::net::TcpStream::connect(*address),
                )
                .await
                {
                    Ok(Ok(stream)) => Ok(Box::new(stream)),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "Agent Host tcp endpoint {address} did not answer within 3 seconds"
                        ),
                    )),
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
            Self::Tcp(_) => {
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) {
                    EndpointState::Absent
                } else {
                    EndpointState::Other
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_tcp_endpoints_parse() {
        assert_eq!(
            Endpoint::parse("tcp://127.0.0.1:26511").unwrap(),
            Endpoint::Tcp("127.0.0.1:26511".parse().unwrap())
        );
        assert_eq!(
            Endpoint::parse("tcp://[::1]:26512").unwrap(),
            Endpoint::Tcp("[::1]:26512".parse().unwrap())
        );
    }

    #[test]
    fn non_loopback_tcp_endpoints_are_rejected() {
        let error = Endpoint::parse("tcp://192.0.2.1:26511").unwrap_err();
        assert!(error.to_string().contains("loopback"));
        let error = Endpoint::parse("tcp://example.com:26511").unwrap_err();
        assert!(error
            .to_string()
            .contains("invalid Agent Host tcp endpoint"));
    }

    #[cfg(windows)]
    #[test]
    fn named_pipes_accept_both_separator_forms() {
        let expected = Endpoint::Pipe(PathBuf::from(r"\\.\pipe\byok-ssh-dev"));
        assert_eq!(Endpoint::parse(r"\\.\pipe\byok-ssh-dev").unwrap(), expected);
        assert_eq!(Endpoint::parse("//./pipe/byok-ssh-dev").unwrap(), expected);
    }

    #[cfg(windows)]
    #[test]
    fn named_pipes_allow_forward_slashes_in_names() {
        let expected = Endpoint::Pipe(PathBuf::from(r"\\.\pipe\byok/ssh"));
        assert_eq!(Endpoint::parse(r"\\.\pipe\byok/ssh").unwrap(), expected);
        assert_eq!(Endpoint::parse("//./pipe/byok/ssh").unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn named_pipes_are_rejected_on_unix() {
        let error = Endpoint::parse(r"\\.\pipe\byok-ssh-dev").unwrap_err();
        assert!(error.to_string().contains("requires Windows"));
    }

    #[test]
    fn relative_and_empty_endpoints_are_rejected() {
        assert!(Endpoint::parse("").is_err());
        assert!(Endpoint::parse("agent.sock").is_err());
        assert!(Endpoint::parse(r"\\.\pipe\").is_err());
        assert!(Endpoint::parse(r"\\.\pipe\a\b").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn absolute_paths_parse_as_unix_sockets() {
        assert_eq!(
            Endpoint::parse("/tmp/byok-agent.sock").unwrap(),
            Endpoint::Unix(PathBuf::from("/tmp/byok-agent.sock"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn unix_socket_paths_are_rejected_on_windows() {
        let error = Endpoint::parse(r"C:\Users\me\byok-agent.sock").unwrap_err();
        assert!(error.to_string().contains("requires a Unix desktop"));
    }
}
