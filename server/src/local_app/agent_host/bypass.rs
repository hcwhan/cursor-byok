//! Implements the in-process-only Agent Host plan: stop daemons, lock their roots, and hold placeholder endpoints.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use sqlx::{Connection, SqliteConnection};

use super::{
    endpoint::{
        cursor_backend_url, daemon_endpoints_for_roots, daemon_roots_with_backend,
        endpoint_for_root, Endpoint,
    },
    placeholder::Placeholder,
    shutdown::stop_idle_daemons,
};
use crate::Result;

const BACKEND_URL_REFRESH: Duration = Duration::from_secs(10);

pub(super) struct BypassOutcome {
    pub busy: bool,
    pub active: bool,
    pub error: Option<String>,
    pub missing_roots: usize,
}

pub(super) struct BypassPlan {
    // Placeholders must drop before the root locks; dropping a socket after its
    // lock is released can race a daemon that is starting again.
    placeholders: HashMap<Endpoint, Placeholder>,
    locks: Vec<(PathBuf, SqliteConnection)>,
    roots: Vec<PathBuf>,
    expected_roots: Vec<PathBuf>,
    missing_roots: Vec<PathBuf>,
    endpoints: Vec<Endpoint>,
    backend_url: Option<String>,
    backend_read_at: Option<Instant>,
    last_error: Option<String>,
}

impl BypassPlan {
    pub(super) fn new() -> Self {
        Self {
            placeholders: HashMap::new(),
            locks: Vec::new(),
            roots: Vec::new(),
            expected_roots: Vec::new(),
            missing_roots: Vec::new(),
            endpoints: Vec::new(),
            backend_url: None,
            backend_read_at: None,
            last_error: None,
        }
    }

    pub(super) fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub(super) fn missing_roots(&self) -> &[PathBuf] {
        &self.missing_roots
    }

    pub(super) fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }

    pub(super) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Cheap discovery pass: refresh the backend URL cache and recompute the
    /// expected roots and endpoints without stopping daemons or taking locks.
    pub(super) async fn discover(&mut self) -> bool {
        let backend_url = self.refresh_backend_url().await;
        let roots = daemon_roots_with_backend(backend_url.as_deref());
        let endpoints = daemon_endpoints_for_roots(&roots);
        let changed = self.expected_roots != roots || self.endpoints != endpoints;
        self.expected_roots = roots;
        self.endpoints = endpoints;
        changed
    }

    pub(super) async fn reconcile(&mut self) -> BypassOutcome {
        if self.expected_roots.is_empty() {
            self.discover().await;
        }
        let roots = self.expected_roots.clone();
        let skip = self
            .placeholders
            .keys()
            .cloned()
            .collect::<HashSet<Endpoint>>();
        let summary = stop_idle_daemons(&self.endpoints, &skip).await;
        if !summary.busy.is_empty() {
            tracing::debug!(
                count = summary.busy.len(),
                "the Agent Host is busy; the guard retries while it is idle"
            );
        }
        let mut errors = summary.errors;
        let lock_failures = self.lock_roots(&roots).await;
        self.roots = self
            .locks
            .iter()
            .map(|(root, _)| root.clone())
            .collect::<Vec<_>>();
        let mut active = !self.roots.is_empty() && lock_failures.is_empty();
        for root in self.roots.clone() {
            let endpoint = endpoint_for_root(&root);
            if self
                .placeholders
                .get(&endpoint)
                .is_some_and(|placeholder| !placeholder.is_finished())
            {
                continue;
            }
            if let Some(placeholder) = self.placeholders.remove(&endpoint) {
                placeholder.stop().await;
            }
            match Placeholder::start(endpoint.clone()).await {
                Ok(placeholder) => {
                    self.placeholders.insert(endpoint, placeholder);
                }
                Err(error) => {
                    active = false;
                    errors.push((endpoint, error.to_string()));
                }
            }
        }
        self.last_error = lock_failures
            .first()
            .map(|(root, error)| format!("{}: {error}", root.display()))
            .or_else(|| {
                errors
                    .first()
                    .map(|(endpoint, error)| format!("{}: {error}", endpoint.display()))
            });
        BypassOutcome {
            busy: !summary.busy.is_empty(),
            active,
            error: self.last_error.clone(),
            missing_roots: lock_failures.len(),
        }
    }

    pub(super) async fn stop(&mut self) {
        for (_, placeholder) in self.placeholders.drain() {
            placeholder.stop().await;
        }
        for (_, mut connection) in self.locks.drain(..) {
            let _ = sqlx::query("ROLLBACK").execute(&mut connection).await;
            let _ = connection.close().await;
        }
        self.roots.clear();
        self.expected_roots.clear();
        self.missing_roots.clear();
        self.endpoints.clear();
        self.backend_url = None;
        self.backend_read_at = None;
        self.last_error = None;
    }

    async fn refresh_backend_url(&mut self) -> Option<String> {
        let refresh = match self.backend_read_at {
            None => true,
            Some(read_at) => read_at.elapsed() >= BACKEND_URL_REFRESH,
        };
        if refresh {
            self.backend_url = cursor_backend_url().await;
            self.backend_read_at = Some(Instant::now());
        }
        self.backend_url.clone()
    }

    async fn lock_roots(&mut self, roots: &[PathBuf]) -> Vec<(PathBuf, String)> {
        let mut failures = Vec::new();
        for root in roots {
            if self.locks.iter().any(|(locked, _)| locked == root) {
                continue;
            }
            match lock_root(root).await {
                Ok(connection) => self.locks.push((root.clone(), connection)),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        root = %root.display(),
                        "could not hold the Agent Host storage root"
                    );
                    failures.push((root.clone(), error.to_string()));
                }
            }
        }
        self.missing_roots = failures.iter().map(|(root, _)| root.clone()).collect();
        failures
    }
}

async fn lock_root(root: &Path) -> Result<SqliteConnection> {
    std::fs::create_dir_all(root)?;
    let path = root.join(".agent-host-daemon-lock.sqlite");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let mut connection = SqliteConnection::connect_with(&options).await?;
    sqlx::query("PRAGMA busy_timeout=0")
        .execute(&mut connection)
        .await?;
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut connection)
        .await?;
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_locked_root_keeps_another_lock_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _first = lock_root(root).await.unwrap();
        assert!(lock_root(root).await.is_err());
    }
}
