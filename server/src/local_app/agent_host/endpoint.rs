//! Discovers the Agent Host daemon endpoints and classifies connection failures.

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::Value;
use sqlx::{Connection, Row, SqliteConnection};

use crate::Result;

#[cfg(windows)]
use tokio::net::windows::named_pipe::ClientOptions;
#[cfg(unix)]
use tokio::net::UnixStream;

const DEFAULT_BACKEND_URL: &str = "https://api2.cursor.sh";
const REACTIVE_STORAGE_KEY: &str = "src.vs.platform.reactivestorage.browser.reactiveStorageServiceImpl.persistentStorage.applicationUser";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Endpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(windows)]
    Pipe(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EndpointState {
    Absent,
    #[cfg_attr(unix, allow(dead_code))]
    Busy,
    Other,
}

pub(super) trait AsyncReadWrite: tokio::io::AsyncRead + tokio::io::AsyncWrite {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + ?Sized> AsyncReadWrite for T {}

impl Endpoint {
    pub(super) fn display(&self) -> String {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => path.display().to_string(),
            #[cfg(windows)]
            Self::Pipe(path) => path.display().to_string(),
        }
    }

    pub(super) async fn connect(&self) -> io::Result<Box<dyn AsyncReadWrite + Unpin + Send>> {
        #[cfg(unix)]
        {
            let Endpoint::Unix(path) = self;
            Ok(Box::new(UnixStream::connect(path).await?))
        }
        #[cfg(windows)]
        {
            let Endpoint::Pipe(path) = self;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                match ClientOptions::new().open(path) {
                    Ok(client) => return Ok(Box::new(client)),
                    Err(error)
                        if self.classify(&error) == EndpointState::Busy
                            && tokio::time::Instant::now() < deadline =>
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }

    pub(super) fn classify(&self, error: &io::Error) -> EndpointState {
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
    }
}

pub(super) fn daemon_roots() -> (Vec<PathBuf>, Vec<String>) {
    let Some(home) = dirs::home_dir() else {
        return (
            Vec::new(),
            vec!["cannot resolve the user home directory".into()],
        );
    };
    daemon_roots_under(&home.join(".grok"))
}

fn daemon_roots_under(base: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let mut errors = Vec::new();
    let mut roots = vec![base.join("agent-host-daemon")];
    match std::fs::read_dir(base) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("agent-host-daemon") {
                    continue;
                }
                roots.push(path.clone());
                match std::fs::read_dir(path.join("backends")) {
                    Ok(backends) => {
                        for backend in backends.flatten() {
                            if backend.path().is_dir() {
                                roots.push(backend.path());
                            }
                        }
                    }
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        errors.push(format!("read {}: {error}", path.join("backends").display()));
                    }
                    Err(_) => {}
                }
            }
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            errors.push(format!("read {}: {error}", base.display()));
        }
        Err(_) => {}
    }
    roots.sort();
    roots.dedup();
    (roots, errors)
}

pub(super) fn endpoint_for_root(root: &Path) -> Endpoint {
    #[cfg(unix)]
    {
        Endpoint::Unix(root.join("daemon.sock"))
    }
    #[cfg(windows)]
    {
        Endpoint::Pipe(pipe_name(root))
    }
}

/// The daemon logs into one product root at a time. Prefer the root whose
/// daemon artifacts were written most recently so a Nightly install does not
/// get extra lock files under Stable, and vice versa.
fn active_product_root(roots: &[PathBuf]) -> PathBuf {
    let fallback = roots.first().cloned().unwrap_or_default();
    let mut best = fallback;
    let mut best_time = None;
    for root in roots {
        if root
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|name| name == "backends")
        {
            continue;
        }
        for marker in [
            "daemon.log",
            "daemon.json",
            ".agent-host-daemon-lock.sqlite",
            "daemon.sock",
        ] {
            let Ok(modified) =
                std::fs::metadata(root.join(marker)).and_then(|metadata| metadata.modified())
            else {
                continue;
            };
            let newer = match best_time {
                Some(previous) => modified > previous,
                None => true,
            };
            if newer {
                best_time = Some(modified);
                best = root.clone();
            }
        }
    }
    best
}

/// Roots that a window with this backend URL can use. A non-default backend
/// appends `backends/<sha256(url)[..16]>` to the active product root, so the
/// child is locked before the daemon gets a chance to create it.
pub(super) fn daemon_roots_with_backend(backend_url: Option<&str>) -> (Vec<PathBuf>, Vec<String>) {
    let (mut roots, errors) = daemon_roots();
    let Some(hash) = backend_root_hash(backend_url) else {
        return (roots, errors);
    };
    let active = active_product_root(&roots);
    roots.push(active.join("backends").join(&hash));
    roots.sort();
    roots.dedup();
    (roots, errors)
}

fn backend_root_hash(backend_url: Option<&str>) -> Option<String> {
    let url = backend_url?.trim().trim_end_matches('/');
    if url.is_empty() || url == DEFAULT_BACKEND_URL {
        return None;
    }
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(url.as_bytes());
    Some(hex::encode(digest)[..16].to_string())
}

pub(super) fn daemon_endpoints_for_roots(roots: &[PathBuf]) -> (Vec<Endpoint>, Vec<String>) {
    let mut endpoints = roots
        .iter()
        .map(|root| endpoint_for_root(root))
        .collect::<Vec<_>>();
    let mut errors = Vec::new();
    #[cfg(windows)]
    {
        let (pipes, pipe_errors) = list_daemon_pipes();
        endpoints.extend(pipes.into_iter().map(Endpoint::Pipe));
        errors.extend(pipe_errors);
    }
    endpoints.sort_by_key(Endpoint::display);
    endpoints.dedup();
    (endpoints, errors)
}

/// Reads the Cursor backend URL from its reactive storage so a custom daemon
/// root can be locked before the daemon starts. Callers record failures as
/// discovery diagnostics and fall back to the enumerated roots.
pub(super) async fn cursor_backend_url() -> Result<Option<String>> {
    let path = crate::local_app::account::state_db_path()?;
    cursor_backend_url_from(&path).await
}

async fn cursor_backend_url_from(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .busy_timeout(Duration::from_millis(50));
    let mut connection = SqliteConnection::connect_with(&options).await?;
    let rows = sqlx::query("SELECT CAST(value AS TEXT) AS value FROM ItemTable WHERE key = ?")
        .bind(REACTIVE_STORAGE_KEY)
        .fetch_all(&mut connection)
        .await?;
    if let Some(url) = backend_url_from_rows(&rows) {
        return Ok(Some(url));
    }
    let rows = sqlx::query(
        "SELECT CAST(value AS TEXT) AS value FROM ItemTable \
         WHERE key LIKE ? OR CAST(value AS TEXT) LIKE ? LIMIT 20",
    )
    .bind("%persistentStorage.applicationUser%")
    .bind("%cursorCreds%")
    .fetch_all(&mut connection)
    .await?;
    Ok(backend_url_from_rows(&rows))
}

fn backend_url_from_rows(rows: &[sqlx::sqlite::SqliteRow]) -> Option<String> {
    for row in rows {
        let Ok(value) = row.try_get::<String, _>("value") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&value) else {
            continue;
        };
        if let Some(url) = find_backend_url(&value) {
            return Some(url.to_owned());
        }
    }
    None
}

fn find_backend_url(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => {
            let url = map
                .get("cursorCreds")
                .and_then(|credentials| credentials.get("backendUrl"))
                .and_then(Value::as_str)?;
            let url = url.trim().trim_end_matches('/');
            (!url.is_empty()).then_some(url)
        }
        Value::Array(values) => values.iter().find_map(find_backend_url),
        _ => None,
    }
}

#[cfg(any(windows, test))]
pub(super) fn daemon_root_hash(root: &Path) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(root.to_string_lossy().to_lowercase().as_bytes());
    hex::encode(digest)[..12].to_string()
}

#[cfg(windows)]
fn windows_user_name() -> String {
    let user = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if user.is_empty() {
        "user".to_owned()
    } else {
        user
    }
}

#[cfg(windows)]
fn pipe_name(root: &Path) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\grok-build-desktop-{}-{}",
        windows_user_name(),
        daemon_root_hash(root)
    ))
}

#[cfg(windows)]
fn list_daemon_pipes() -> (Vec<PathBuf>, Vec<String>) {
    let mut pipes = Vec::new();
    let mut errors = Vec::new();
    let prefix = format!("grok-build-desktop-{}-", windows_user_name());
    match std::fs::read_dir(r"\\.\pipe\") {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with(&prefix) && !name.ends_with("-grep") {
                    pipes.push(PathBuf::from(format!(r"\\.\pipe\{name}")));
                }
            }
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            errors.push(format!(r"read \\.\pipe\: {error}"));
        }
        Err(_) => {}
    }
    (pipes, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_hash_matches_the_daemon_pipe() {
        assert_eq!(
            daemon_root_hash(Path::new(r"C:\Users\hcwhan\.grok\agent-host-daemon")),
            "2eec2d7b8524"
        );
    }

    #[test]
    fn a_custom_backend_adds_its_hashed_root() {
        let hash = backend_root_hash(Some("https://custom.example/")).unwrap();
        let (roots, _) = daemon_roots_with_backend(Some("https://custom.example/"));
        assert!(roots
            .iter()
            .any(|root| { root.ends_with(Path::new("backends").join(&hash)) }));
    }

    #[test]
    fn a_root_base_that_is_not_a_directory_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("grok");
        std::fs::write(&base, b"not a directory").unwrap();
        let (roots, errors) = daemon_roots_under(&base);
        assert!(roots
            .iter()
            .any(|root| root == &base.join("agent-host-daemon")));
        assert!(!errors.is_empty());
    }

    #[test]
    fn the_default_backend_keeps_the_product_root() {
        assert!(backend_root_hash(Some("https://api2.cursor.sh/")).is_none());
        assert!(backend_root_hash(None).is_none());
    }

    #[test]
    fn the_active_product_root_prefers_recent_daemon_artifacts() {
        use std::{
            fs::{File, FileTimes},
            time::{Duration, SystemTime},
        };

        let dir = tempfile::tempdir().unwrap();
        let stable = dir.path().join("agent-host-daemon");
        let nightly = dir.path().join("agent-host-daemon-nightly");
        std::fs::create_dir_all(&stable).unwrap();
        std::fs::create_dir_all(&nightly).unwrap();
        let stable_log = stable.join("daemon.log");
        let nightly_log = nightly.join("daemon.log");
        std::fs::write(&stable_log, b"stable").unwrap();
        std::fs::write(&nightly_log, b"nightly").unwrap();
        let now = SystemTime::now();
        File::options()
            .write(true)
            .open(&stable_log)
            .unwrap()
            .set_times(FileTimes::new().set_modified(now - Duration::from_secs(60)))
            .unwrap();
        File::options()
            .write(true)
            .open(&nightly_log)
            .unwrap()
            .set_times(FileTimes::new().set_modified(now))
            .unwrap();
        assert_eq!(active_product_root(&[stable, nightly.clone()]), nightly);
    }

    #[test]
    fn stale_nested_cursor_creds_do_not_win() {
        let value: Value = serde_json::from_str(
            r#"{
                "wrapper": {"cursorCreds": {"backendUrl": "https://stale.example"}},
                "cursorCreds": {"backendUrl": "https://current.example/"}
            }"#,
        )
        .unwrap();
        assert_eq!(find_backend_url(&value), Some("https://current.example"));
    }

    #[tokio::test]
    async fn the_backend_url_is_read_from_reactive_storage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.vscdb");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        sqlx::query("CREATE TABLE ItemTable (key TEXT, value BLOB)")
            .execute(&mut connection)
            .await
            .unwrap();
        sqlx::query("INSERT INTO ItemTable(key, value) VALUES(?, ?)")
            .bind(
                "src.vs.platform.reactivestorage.browser.reactiveStorageServiceImpl\
                 .persistentStorage.applicationUser",
            )
            .bind(r#"{"cursorCreds":{"backendUrl":"https://custom.example/","agentBackendUrlNonPrivacy":{"default":"https://agentn.api5.cursor.sh"}}}"#)
            .execute(&mut connection)
            .await
            .unwrap();
        connection.close().await.unwrap();
        assert_eq!(
            cursor_backend_url_from(&path).await.unwrap().as_deref(),
            Some("https://custom.example")
        );
    }
}
