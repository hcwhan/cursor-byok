//! Manages isolated Google AI Ultra sign-in through the official Pi CLI.
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};

use parking_lot::Mutex as SyncMutex;
use portable_pty::{Child, CommandBuilder, PtySize};
use regex::Regex;
use serde::Deserialize;
use tokio::sync::{watch, Mutex};
use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

use super::{
    binary::{agent_dir, detach_console, sandbox_dir},
    types::{PiAuthState, PiAuthStatus, PI_PROVIDER_ID},
};

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_URL_WAIT: Duration = Duration::from_secs(8);
const CALLBACK_WAIT: Duration = Duration::from_millis(1500);

pub(crate) struct PiAuthManager {
    data_dir: PathBuf,
    login: Mutex<Option<Login>>,
}

#[derive(Clone)]
struct Login {
    binary: PathBuf,
    progress: watch::Receiver<LoginProgress>,
    writer: Arc<SyncMutex<Option<Box<dyn Write + Send>>>>,
    cancellation: CancellationToken,
}

enum LoginProgress {
    Running(Option<String>),
    Finished(Option<String>),
}

impl PiAuthManager {
    pub(crate) fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            login: Mutex::new(None),
        }
    }

    pub(crate) async fn check(&self, binary: Option<&Path>) -> PiAuthStatus {
        let login = self.login.lock().await;
        self.check_locked(binary, login.as_ref()).await
    }

    async fn check_locked(&self, binary: Option<&Path>, login: Option<&Login>) -> PiAuthStatus {
        let login_error = match login.map(|login| login.progress.borrow()).as_deref() {
            Some(LoginProgress::Running(auth_url)) => return logging_in(auth_url.clone()),
            Some(LoginProgress::Finished(error)) => error.clone(),
            None => None,
        };
        let mut status = match binary {
            None => auth_status(PiAuthState::NotInstalled),
            Some(binary) => match self.probe(binary).await {
                Ok(status) => status,
                Err(error) => PiAuthStatus {
                    error: Some(error.to_string()),
                    ..auth_status(PiAuthState::Invalid)
                },
            },
        };
        if login_error.is_some() {
            status.error = login_error;
        }
        status
    }

    async fn probe(&self, binary: &Path) -> Result<PiAuthStatus> {
        self.prepare_directories().await?;
        let mut command = tokio::process::Command::new(std::path::absolute(binary)?);
        detach_console(&mut command);
        command
            .args(["auth", "check", "--provider", PI_PROVIDER_ID, "--json"])
            .env("PI_CODING_AGENT_DIR", agent_dir(&self.data_dir))
            .current_dir(sandbox_dir(&self.data_dir))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(CHECK_TIMEOUT, command.output())
            .await
            .map_err(|_| Error::Provider("Pi auth check timed out".into()))??;
        // Pi reports not_ready and invalid in JSON even when it exits nonzero.
        let reply: AuthReply = serde_json::from_slice(&output.stdout).map_err(|_| {
            Error::Provider(format!(
                "Pi auth check did not return valid JSON ({})",
                output.status
            ))
        })?;
        Ok(PiAuthStatus {
            reason: reply.reason,
            ..auth_status(match reply.status.as_str() {
                "ready" => PiAuthState::Ready,
                "invalid" => PiAuthState::Invalid,
                _ => PiAuthState::LoggedOut,
            })
        })
    }

    pub(crate) async fn start_login(&self, binary: &Path) -> Result<PiAuthStatus> {
        let mut current = self.login.lock().await;
        if let Some(status) = current.as_ref().and_then(Login::running_status) {
            return Ok(status);
        }
        self.prepare_directories().await?;
        let binary = std::path::absolute(binary)?;
        let mut login = Login::spawn(binary.clone(), self.data_dir.clone());
        *current = Some(login.clone());
        drop(current);

        let _ = tokio::time::timeout(
            LOGIN_URL_WAIT,
            login
                .progress
                .wait_for(|status| !matches!(status, LoginProgress::Running(None))),
        )
        .await;
        Ok(self.check(Some(&binary)).await)
    }

    pub(crate) async fn submit_callback(&self, callback_url: &str) -> Result<PiAuthStatus> {
        let callback_url = callback_url.trim();
        if !(callback_url.starts_with("http://") || callback_url.starts_with("https://"))
            || callback_url.chars().any(char::is_control)
        {
            return Err(Error::Config(
                "paste the full HTTP or HTTPS Google callback URL".into(),
            ));
        }
        let mut login = {
            let current = self.login.lock().await;
            current
                .as_ref()
                .filter(|login| {
                    matches!(&*login.progress.borrow(), LoginProgress::Running(Some(_)))
                })
                .cloned()
                .ok_or_else(|| {
                    Error::Config("no Pi Google sign-in is waiting for a callback".into())
                })?
        };
        let writer = Arc::clone(&login.writer);
        let callback = format!("{callback_url}\r\n");
        let write = tokio::task::spawn_blocking(move || -> io::Result<()> {
            if let Some(writer) = writer.lock().as_mut() {
                writer.write_all(callback.as_bytes())?;
                writer.flush()?;
            }
            Ok(())
        });
        let wait = async {
            write.await.map_err(|error| {
                Error::Provider(format!("Pi callback writer failed: {error}"))
            })??;
            let _ = login
                .progress
                .wait_for(|progress| matches!(progress, LoginProgress::Finished(_)))
                .await;
            Ok::<_, Error>(())
        };
        if let Ok(result) = tokio::time::timeout(CALLBACK_WAIT, wait).await {
            result?;
        }
        Ok(self.check(Some(&login.binary)).await)
    }

    pub(crate) async fn cancel_login(&self, binary: Option<&Path>) -> PiAuthStatus {
        let mut current = self.login.lock().await;
        if let Some(login) = current.take() {
            if let Err(error) = login.stop().await {
                return PiAuthStatus {
                    error: Some(error.to_string()),
                    ..auth_status(PiAuthState::Invalid)
                };
            }
        }
        self.check_locked(binary, None).await
    }

    pub(crate) async fn logout(&self, binary: Option<&Path>) -> Result<PiAuthStatus> {
        let mut current = self.login.lock().await;
        if let Some(login) = current.take() {
            login.stop().await?;
        }
        let file = agent_dir(&self.data_dir).join("auth.json");
        match tokio::fs::read(&file).await {
            Ok(json) => {
                let mut credentials: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_slice(&json).map_err(|_| {
                        Error::Config(
                            "Pi profile auth.json is not a valid credential object".into(),
                        )
                    })?;
                if credentials.remove(PI_PROVIDER_ID).is_some() {
                    let mut staged = tempfile::NamedTempFile::new_in(file.parent().unwrap())?;
                    serde_json::to_writer(&mut staged, &credentials)?;
                    staged.as_file().sync_all()?;
                    staged.persist(file).map_err(|error| error.error)?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(self.check_locked(binary, None).await)
    }

    async fn prepare_directories(&self) -> Result<()> {
        let profile = agent_dir(&self.data_dir);
        let mut builder = tokio::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&profile).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).await?;
        }
        tokio::fs::create_dir_all(sandbox_dir(&self.data_dir)).await?;
        Ok(())
    }
}

impl Drop for PiAuthManager {
    fn drop(&mut self) {
        if let Some(login) = self.login.get_mut().as_ref() {
            login.cancellation.cancel();
        }
    }
}

#[derive(Deserialize)]
struct AuthReply {
    status: String,
    reason: Option<String>,
}

fn auth_status(state: PiAuthState) -> PiAuthStatus {
    PiAuthStatus {
        state,
        auth_url: None,
        reason: None,
        error: None,
    }
}

fn logging_in(auth_url: Option<String>) -> PiAuthStatus {
    PiAuthStatus {
        auth_url,
        ..auth_status(PiAuthState::LoggingIn)
    }
}

impl Login {
    fn spawn(binary: PathBuf, data_dir: PathBuf) -> Self {
        let (progress_tx, progress) = watch::channel(LoginProgress::Running(None));
        let writer = Arc::new(SyncMutex::new(None));
        let cancellation = CancellationToken::new();
        let login = Self {
            binary,
            progress,
            writer,
            cancellation,
        };
        let worker = login.clone();
        tokio::task::spawn_blocking(move || {
            let result = worker.run(&data_dir, &progress_tx);
            progress_tx.send_replace(LoginProgress::Finished(
                result.err().map(|error| error.to_string()),
            ));
        });
        login
    }

    fn run(&self, data_dir: &Path, progress: &watch::Sender<LoginProgress>) -> Result<()> {
        if self.cancellation.is_cancelled() {
            return Ok(());
        }
        // Pi v1.9.0 rejects normal pipes before printing an authorization URL.
        let pty = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 1024,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| {
                Error::Provider(format!("cannot open a terminal for Pi sign-in: {error}"))
            })?;
        let reader = pty.master.try_clone_reader().map_err(|error| {
            Error::Provider(format!("cannot read the Pi sign-in terminal: {error}"))
        })?;
        let writer = pty.master.take_writer().map_err(|error| {
            Error::Provider(format!("cannot write the Pi sign-in terminal: {error}"))
        })?;
        let mut command = CommandBuilder::new(&self.binary);
        command.args(["auth", "login", PI_PROVIDER_ID, "--no-browser"]);
        command.env("PI_CODING_AGENT_DIR", agent_dir(data_dir));
        command.cwd(sandbox_dir(data_dir));
        let mut child = LoginChild(pty.slave.spawn_command(command).map_err(|error| {
            Error::Provider(format!("cannot start Pi Google sign-in: {error}"))
        })?);
        drop(pty.slave);
        *self.writer.lock() = Some(writer);
        let updates = progress.clone();
        tokio::task::spawn_blocking(move || read_authorization_url(reader, &updates));

        let result = (|| loop {
            if let Some(status) = child.0.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(Error::Provider(format!(
                        "Pi Google sign-in exited with {status}"
                    )))
                };
            }
            if self.cancellation.is_cancelled() {
                child.0.kill()?;
                child.0.wait()?;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(25));
        })();
        drop(child);
        drop(pty.master);
        self.writer.lock().take();
        result
    }

    fn running_status(&self) -> Option<PiAuthStatus> {
        match &*self.progress.borrow() {
            LoginProgress::Running(auth_url) => Some(logging_in(auth_url.clone())),
            LoginProgress::Finished(_) => None,
        }
    }

    async fn stop(mut self) -> Result<()> {
        if self.running_status().is_none() {
            return Ok(());
        }
        self.cancellation.cancel();
        let _ = self
            .progress
            .wait_for(|progress| matches!(progress, LoginProgress::Finished(_)))
            .await
            .map_err(|_| Error::Provider("Pi Google sign-in stopped reporting progress".into()))?;
        Ok(())
    }
}

struct LoginChild(Box<dyn Child + Send + Sync>);

impl Drop for LoginChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn read_authorization_url(reader: impl Read, progress: &watch::Sender<LoginProgress>) {
    static ANSI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1B(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1B]*(?:\x07|\x1B\\)|[@-_])")
            .expect("static ANSI escape pattern")
    });

    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut sent = false;
    // Keep draining the PTY through exit. The terminal may echo the callback;
    // only the authorization URL is retained, and the transcript is never logged.
    while let Ok(1..) = reader.read_until(b'\n', &mut line) {
        if !sent {
            let raw = String::from_utf8_lossy(&line);
            let plain = ANSI.replace_all(&raw, "");
            if let Some((_, suffix)) = plain.split_once("https://accounts.google.com/") {
                let tail = suffix.split_ascii_whitespace().next().unwrap_or_default();
                let url = format!("https://accounts.google.com/{tail}");
                sent = progress.send_if_modified(|state| {
                    if let LoginProgress::Running(slot @ None) = state {
                        *slot = Some(url);
                        true
                    } else {
                        false
                    }
                });
            }
        }
        line.clear();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth?state=mock";
    const GOOD_CALLBACK: &str = "http://127.0.0.1:43210/oauth2callback?code=mock&state=mock";

    fn fake_pi(root: &Path) -> PathBuf {
        let binary = root.join("fake-pi");
        fs::write(&binary, r#"#!/bin/sh
set -eu
test "$1" = auth
case "$2" in
  check)
    test "$3 $4 $5" = '--provider google-ai-ultra --json'
    if [ -f "$PI_CODING_AGENT_DIR/invalid" ]; then
      printf '{"status":"invalid","reason":"credentials_invalid"}\n'
      exit 2
    fi
    if /usr/bin/grep -q '"google-ai-ultra"' "$PI_CODING_AGENT_DIR/auth.json" 2>/dev/null; then
      printf '{"status":"ready"}\n'
    else
      printf '{"status":"not_ready","reason":"credentials_not_configured"}\n'
      exit 1
    fi
    ;;
  login)
    test "$3 $4" = 'google-ai-ultra --no-browser'
    test -t 0 && test -t 1 || exit 19
    printf '%s\n' "$$" >> "$PI_CODING_AGENT_DIR/login-pids"
    printf '\033[32mOpen this URL:\n  https://accounts.google.com/o/oauth2/\033[1mv2/auth?state=mock\033[0m\n' >&2
    IFS= read -r callback
    test "$callback" = 'http://127.0.0.1:43210/oauth2callback?code=mock&state=mock'
    printf '{"google-ai-ultra":{"type":"oauth"},"other":{"type":"api_key"}}\n' > "$PI_CODING_AGENT_DIR/auth.json"
    ;;
  *) exit 20 ;;
esac
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        binary
    }

    #[tokio::test]
    async fn checks_not_installed_logged_out_ready_and_invalid_without_reading_personal_auth() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PiAuthManager::new(temp.path().to_owned());
        let binary = fake_pi(temp.path());
        assert_eq!(manager.check(None).await.state, PiAuthState::NotInstalled);
        let status = manager.check(Some(&binary)).await;
        assert_eq!(status.state, PiAuthState::LoggedOut);
        assert_eq!(status.reason.as_deref(), Some("credentials_not_configured"));

        let profile = agent_dir(temp.path());
        assert_eq!(
            fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(
            profile.join("auth.json"),
            br#"{"google-ai-ultra":{"type":"oauth"}}"#,
        )
        .unwrap();
        assert_eq!(manager.check(Some(&binary)).await.state, PiAuthState::Ready);
        fs::write(profile.join("invalid"), "").unwrap();
        let status = manager.check(Some(&binary)).await;
        assert_eq!(status.state, PiAuthState::Invalid);
        assert_eq!(status.reason.as_deref(), Some("credentials_invalid"));
    }

    #[tokio::test]
    async fn captures_the_pty_url_submits_callback_and_logs_out_only_ultra() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PiAuthManager::new(temp.path().to_owned());
        let binary = fake_pi(temp.path());

        let status = manager.start_login(&binary).await.unwrap();
        assert_eq!(status.state, PiAuthState::LoggingIn);
        assert_eq!(status.auth_url.as_deref(), Some(AUTH_URL));
        assert_eq!(manager.start_login(&binary).await.unwrap(), status);
        assert_eq!(manager.check(Some(&binary)).await, status);
        assert!(manager.submit_callback("not a URL").await.is_err());
        assert_eq!(
            manager.submit_callback(GOOD_CALLBACK).await.unwrap().state,
            PiAuthState::Ready
        );

        assert_eq!(
            manager.logout(Some(&binary)).await.unwrap().state,
            PiAuthState::LoggedOut
        );
        let file = agent_dir(temp.path()).join("auth.json");
        let remaining: serde_json::Value =
            serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(remaining, serde_json::json!({"other": {"type": "api_key"}}));
    }

    #[tokio::test]
    async fn cancels_the_pty_child_and_allows_a_new_login() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PiAuthManager::new(temp.path().to_owned());
        let binary = fake_pi(temp.path());
        assert_eq!(
            manager
                .start_login(&binary)
                .await
                .unwrap()
                .auth_url
                .as_deref(),
            Some(AUTH_URL)
        );
        assert_eq!(
            manager.cancel_login(Some(&binary)).await.state,
            PiAuthState::LoggedOut
        );
        assert!(manager.submit_callback(GOOD_CALLBACK).await.is_err());
        assert_eq!(
            manager
                .start_login(&binary)
                .await
                .unwrap()
                .auth_url
                .as_deref(),
            Some(AUTH_URL)
        );
        assert_eq!(
            manager.cancel_login(Some(&binary)).await.state,
            PiAuthState::LoggedOut
        );
        let pids = fs::read_to_string(agent_dir(temp.path()).join("login-pids")).unwrap();
        let pids: Vec<_> = pids.lines().collect();
        assert_eq!(pids.len(), 2);
        for pid in pids {
            assert!(!std::process::Command::new("/bin/kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success());
        }
    }
}
