//! Launches Grok Build with network settings inherited by its Agent Host.

use std::{ffi::OsString, path::Path, time::Duration};

use prost::Message;
use tokio::process::Command;

use crate::{Error, Result};

const APP_NAME: &str = "Grok Build.app";
const BUNDLE_ID: &str = "com.todesktop.230313mzl4w4u92";

pub(super) fn bundles(home: Option<&Path>) -> impl Iterator<Item = std::path::PathBuf> {
    home.map(|home| home.join("Applications").join(APP_NAME))
        .into_iter()
        .chain([Path::new("/Applications").join(APP_NAME)])
}

pub(super) async fn launch(proxy: &str, ca: &Path) -> Result<()> {
    let home = dirs::home_dir()
        .ok_or_else(|| Error::Config("cannot resolve home for Grok Build".into()))?;
    let app = bundles(Some(&home))
        .find(|bundle| bundle.is_dir())
        .ok_or_else(|| Error::Config("Grok Build.app is not installed in Applications".into()))?;
    let running = Command::new("/usr/bin/osascript")
        .args(["-e", &format!("application id \"{BUNDLE_ID}\" is running")])
        .output()
        .await?;
    if !running.status.success() || running.stdout != b"false\n" {
        return Err(Error::Config("Quit Grok Build before launching it with the BYOK proxy; running windows keep their original environment".into()));
    }
    stop_idle_daemon(&home.join(".grok/agent-host-daemon/daemon.sock")).await?;
    if !Command::new("/usr/bin/open")
        .args(launch_args(&app, proxy, ca))
        .status()
        .await?
        .success()
    {
        return Err(Error::Config(
            "macOS refused to launch Grok Build with the BYOK proxy".into(),
        ));
    }
    Ok(())
}

fn launch_args(app: &Path, proxy: &str, ca: &Path) -> Vec<OsString> {
    let mut args = vec![OsString::from("-a"), app.as_os_str().into()];
    for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        args.extend(["--env".into(), format!("{name}={proxy}").into()]);
    }
    let mut cert = OsString::from("NODE_EXTRA_CA_CERTS=");
    cert.push(ca);
    args.extend(["--env".into(), cert]);
    args.extend(["--env".into(), "NODE_USE_ENV_PROXY=1".into()]);
    for name in ["NO_PROXY", "no_proxy"] {
        args.extend([
            "--env".into(),
            format!("{name}=localhost,127.0.0.1,::1").into(),
        ]);
    }
    args
}

#[derive(Clone, PartialEq, Message)]
struct ShutdownRequest {
    #[prost(string, tag = "1")]
    reason: String,
    #[prost(bool, tag = "3")]
    only_if_no_running_work: bool,
}

#[derive(Clone, PartialEq, Message)]
struct ShutdownResponse {
    #[prost(bool, tag = "1")]
    scheduled: bool,
}

async fn daemon_running(socket: &Path) -> Result<bool> {
    match tokio::net::UnixStream::connect(socket).await {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

async fn stop_idle_daemon(socket: &Path) -> Result<()> {
    if !daemon_running(socket).await? {
        return Ok(());
    }
    let (mut sender, connection) = hudsucker::hyper::client::conn::http2::handshake(
        hudsucker::hyper_util::rt::TokioExecutor::new(),
        hudsucker::hyper_util::rt::TokioIo::new(tokio::net::UnixStream::connect(socket).await?),
    )
    .await
    .map_err(|error| Error::Protocol(format!("connect to Grok Build Agent Host: {error}")))?;
    tokio::spawn(connection);
    let shutdown = ShutdownRequest {
        reason: "Apply BYOK proxy environment".into(),
        only_if_no_running_work: true,
    };
    let request =
        axum::http::Request::post("http://localhost/agent.v1.AgentHostService/ShutdownDaemon")
            .header("content-type", "application/proto")
            .header("connect-protocol-version", "1")
            .body(axum::body::Body::from(shutdown.encode_to_vec()))
            .expect("static shutdown request");
    let response = tokio::time::timeout(Duration::from_secs(3), async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| Error::Protocol(format!("stop Grok Build Agent Host: {error}")))?;
        if !response.status().is_success() {
            return Ok::<bool, Error>(false);
        }
        let bytes = axum::body::to_bytes(axum::body::Body::new(response.into_body()), 1024)
            .await
            .map_err(|error| {
                Error::Protocol(format!(
                    "read Grok Build Agent Host shutdown reply: {error}"
                ))
            })?;
        Ok(ShutdownResponse::decode(bytes)?.scheduled)
    })
    .await
    .map_err(|_| {
        Error::Config("Grok Build Agent Host did not answer the idle shutdown request".into())
    })??;
    if !response {
        return Err(Error::Config("Grok Build Agent Host did not agree to stop while idle; let any running agents finish before retrying".into()));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while daemon_running(socket).await? {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<(), Error>(())
    })
    .await
    .map_err(|_| {
        Error::Config(
            "Grok Build Agent Host is still stopping; try again once it has exited".into(),
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[tokio::test]
    async fn a_busy_daemon_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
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
        assert!(stop_idle_daemon(&path)
            .await
            .unwrap_err()
            .to_string()
            .contains("running agents"));
        daemon.abort();
    }

    #[test]
    fn agent_host_inherits_the_same_loopback_proxy_and_public_ca() {
        let args = launch_args(
            Path::new("/Applications/Grok Build.app"),
            "http://127.0.0.1:65443",
            Path::new("/tmp/public ca.crt"),
        );
        for setting in [
            "HTTPS_PROXY=http://127.0.0.1:65443",
            "https_proxy=http://127.0.0.1:65443",
            "HTTP_PROXY=http://127.0.0.1:65443",
            "http_proxy=http://127.0.0.1:65443",
            "NODE_EXTRA_CA_CERTS=/tmp/public ca.crt",
            "NODE_USE_ENV_PROXY=1",
            "no_proxy=localhost,127.0.0.1,::1",
        ] {
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "--env" && pair[1] == OsStr::new(setting)));
        }
        assert!(!args.iter().any(|arg| arg == "-n"));
    }
}
