//! Keeps a running Grok Build inherited from BYOK's proxy environment, relaunching it when it was opened plain.

use std::{ffi::OsString, path::Path, time::Duration};

use prost::Message;
use tokio::process::Command;

use crate::{Error, Result};

const APP_NAME: &str = "Grok Build.app";
const BUNDLE_ID: &str = "com.todesktop.230313mzl4w4u92";
/// macOS launches GUI apps without the env the proxy needs, and once running an
/// app cannot take new env. The only fix is a relaunch, which this caps so a
/// broken detection cannot restart the user's editor forever.
const MAX_RELAUNCHES: u32 = 3;

pub(super) fn bundles(home: Option<&Path>) -> impl Iterator<Item = std::path::PathBuf> {
    home.map(|home| home.join("Applications").join(APP_NAME))
        .into_iter()
        .chain([Path::new("/Applications").join(APP_NAME)])
}

/// How the editor on the machine relates to the BYOK proxy right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditorState {
    /// No editor process is running.
    Absent,
    /// Running and launched with the proxy env, so its Agent Host inherits it.
    Managed,
    /// Running without the proxy env; conversations will bypass BYOK.
    Unmanaged(u32),
}

pub(super) enum Relaunch {
    Done,
    BusyDaemon,
}

pub(super) fn decide(
    state: EditorState,
    takeover_enabled: bool,
    relaunches: u32,
) -> Option<RelaunchIntent> {
    if !takeover_enabled || relaunches >= MAX_RELAUNCHES {
        return None;
    }
    match state {
        EditorState::Unmanaged(_) => Some(RelaunchIntent::Replace),
        EditorState::Absent | EditorState::Managed => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RelaunchIntent {
    Replace,
}

/// The editor is managed when launchd gave it both the env-proxy opt-in and a
/// proxy address; the daemon the editor spawns inherits this environment.
pub(super) fn managed_environment(environment: &str) -> bool {
    let has = |key: &str| {
        environment
            .split_whitespace()
            .any(|entry| entry.starts_with(&format!("{key}=http://")))
    };
    environment
        .split_whitespace()
        .any(|entry| entry == "NODE_USE_ENV_PROXY=1")
        && (has("HTTPS_PROXY") || has("https_proxy"))
}

/// Finds the editor's main process: `pgrep -fl` output lines look like
/// `11191 /Applications/Grok Build.app/Contents/MacOS/Cursor`. Helper processes
/// live under `Contents/Frameworks`, so the exact executable filters them out.
pub(super) fn editor_pid(pgrep_output: &str) -> Option<u32> {
    let needle = format!("{APP_NAME}/Contents/MacOS/Cursor");
    pgrep_output.lines().find_map(|line| {
        let (pid, command) = line.trim().split_once(char::is_whitespace)?;
        if command.trim_end().ends_with(&needle) {
            pid.trim().parse().ok()
        } else {
            None
        }
    })
}

/// The env block `ps eww` appends after the command, when macOS exposes it.
/// Launchd-spawned GUI apps expose it; the daemon process does not, which is
/// why the editor itself is the probe.
pub(super) fn process_environment(ps_output: &str) -> &str {
    ps_output.trim()
}

async fn editor_pid_live() -> Result<Option<u32>> {
    let output = Command::new("/usr/bin/pgrep")
        .args(["-fl", &format!("{APP_NAME}/Contents/MacOS/Cursor")])
        .output()
        .await?;
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(editor_pid(&text))
}

async fn environment_of(pid: u32) -> Result<Option<String>> {
    let output = Command::new("/bin/ps")
        .args(["eww", "-o", "command", &pid.to_string()])
        .output()
        .await?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}

pub(super) async fn editor_state() -> Result<EditorState> {
    let Some(pid) = editor_pid_live().await? else {
        return Ok(EditorState::Absent);
    };
    let environment = environment_of(pid).await?.unwrap_or_default();
    Ok(if managed_environment(process_environment(&environment)) {
        EditorState::Managed
    } else {
        EditorState::Unmanaged(pid)
    })
}

/// Quits the editor through AppleScript so document windows close cleanly, then
/// relaunches it with the proxy env. The Agent Host daemon is stopped first:
/// the editor would otherwise reattach to the surviving daemon, which keeps the
/// unproxied environment it already runs with.
pub(super) async fn relaunch(proxy: &str, ca: &Path) -> Result<Relaunch> {
    let home = dirs::home_dir()
        .ok_or_else(|| Error::Config("cannot resolve home for Grok Build".into()))?;
    let app = bundles(Some(&home))
        .find(|bundle| bundle.is_dir())
        .ok_or_else(|| Error::Config("Grok Build.app is not installed in Applications".into()))?;
    match stop_idle_daemon(&home.join(".grok/agent-host-daemon/daemon.sock")).await? {
        DaemonStop::Stopped => {}
        DaemonStop::Busy => return Ok(Relaunch::BusyDaemon),
    }
    if editor_pid_live().await?.is_some() {
        let quit = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                &format!("tell application id \"{BUNDLE_ID}\" to quit"),
            ])
            .output()
            .await?;
        if !quit.status.success() {
            return Err(Error::Config(format!(
                "macOS refused to quit Grok Build: {}",
                String::from_utf8_lossy(&quit.stderr).trim()
            )));
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            while editor_pid_live().await?.is_some() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Ok::<(), Error>(())
        })
        .await
        .map_err(|_| Error::Config("Grok Build did not quit within 15 seconds".into()))??;
    }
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
    Ok(Relaunch::Done)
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

enum DaemonStop {
    Stopped,
    Busy,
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

async fn stop_idle_daemon(socket: &Path) -> Result<DaemonStop> {
    if !daemon_running(socket).await? {
        return Ok(DaemonStop::Stopped);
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
        // The daemon answers busy when any conversation is mid-turn; killing it
        // then would interrupt the user's running agents.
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
    if !scheduled {
        return Ok(DaemonStop::Busy);
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while daemon_running(socket).await? {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<(), Error>(())
    })
    .await
    .map_err(|_| {
        Error::Config("Grok Build Agent Host is still stopping; retrying next check".into())
    })??;
    Ok(DaemonStop::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn an_editor_with_the_proxy_env_counts_as_managed() {
        let managed = "Cursor OSLogRateLimit=64 NODE_USE_ENV_PROXY=1 HTTPS_PROXY=http://127.0.0.1:65510 USER=zker";
        assert!(managed_environment(process_environment(managed)));
        let lowercase = "Cursor https_proxy=http://127.0.0.1:65510 NODE_USE_ENV_PROXY=1";
        assert!(managed_environment(process_environment(lowercase)));
    }

    #[test]
    fn a_plain_editor_or_a_missing_optin_counts_as_unmanaged() {
        let plain = "Cursor OSLogRateLimit=64 USER=zker COMMAND_MODE=unix2003";
        assert!(!managed_environment(process_environment(plain)));
        let proxy_without_optin = "Cursor HTTPS_PROXY=http://127.0.0.1:65510";
        assert!(!managed_environment(process_environment(
            proxy_without_optin
        )));
        assert!(!managed_environment(""));
    }

    #[test]
    fn pgrep_lines_yield_only_the_main_process() {
        let output = "11191 /Applications/Grok Build.app/Contents/MacOS/Cursor\n11240 /Applications/Grok Build.app/Contents/Frameworks/Cursor Helper\n";
        assert_eq!(editor_pid(output), Some(11191));
        assert_eq!(editor_pid(""), None);
        assert_eq!(
            editor_pid("11240 /Applications/Grok Build.app/Contents/Frameworks/Cursor Helper\n"),
            None
        );
    }

    #[test]
    fn the_guard_replaces_an_unmanaged_editor_until_the_cap() {
        assert_eq!(
            decide(EditorState::Unmanaged(11191), true, 0),
            Some(RelaunchIntent::Replace)
        );
        assert_eq!(decide(EditorState::Managed, true, 0), None);
        assert_eq!(decide(EditorState::Absent, true, 0), None);
        assert_eq!(decide(EditorState::Unmanaged(11191), false, 0), None);
        assert_eq!(
            decide(EditorState::Unmanaged(11191), true, MAX_RELAUNCHES),
            None,
            "a detection bug must not restart the editor forever"
        );
    }

    #[test]
    fn a_busy_daemon_is_not_replaced() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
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
            assert!(matches!(
                stop_idle_daemon(&path).await.unwrap(),
                DaemonStop::Busy
            ));
            daemon.abort();
        });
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
