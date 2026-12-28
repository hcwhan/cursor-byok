//! Implements the in-process-only Agent Host plan: stop daemons, lock their roots, and hold placeholder endpoints.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use sqlx::{Connection, SqliteConnection};
use tokio_util::sync::CancellationToken;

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
    backend_error: Option<String>,
    last_error: Option<String>,
    discovery_error: Option<String>,
    release_error: Option<String>,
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
            backend_error: None,
            last_error: None,
            discovery_error: None,
            release_error: None,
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
        self.release_error
            .as_deref()
            .or(self.last_error.as_deref())
            .or(self.discovery_error.as_deref())
    }

    pub(super) fn release_failed(&self) -> bool {
        self.release_error.is_some()
    }

    pub(super) fn record_release_error(&mut self, error: String) {
        self.release_error = Some(error);
    }

    /// Cheap discovery pass: refresh the backend URL cache and recompute the
    /// expected roots and endpoints without stopping daemons or taking locks.
    pub(super) async fn discover(&mut self) -> bool {
        let backend_url = self.refresh_backend_url().await;
        let (roots, mut errors) = daemon_roots_with_backend(backend_url.as_deref());
        let (endpoints, endpoint_errors) = daemon_endpoints_for_roots(&roots);
        errors.extend(endpoint_errors);
        if let Some(error) = self.backend_error.clone() {
            errors.insert(0, error);
        }
        self.discovery_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        };
        let changed = self.expected_roots != roots || self.endpoints != endpoints;
        self.expected_roots = roots;
        self.endpoints = endpoints;
        changed
    }

    pub(super) async fn reconcile(&mut self, cancel: &CancellationToken) -> Option<BypassOutcome> {
        if self.expected_roots.is_empty() {
            self.discover().await;
        }
        if cancel.is_cancelled() {
            return None;
        }
        let roots = self.expected_roots.clone();
        let skip = self
            .placeholders
            .keys()
            .cloned()
            .collect::<HashSet<Endpoint>>();
        let summary = stop_idle_daemons(&self.endpoints, &skip, cancel).await;
        if summary.cancelled {
            return None;
        }
        if !summary.busy.is_empty() {
            tracing::debug!(
                count = summary.busy.len(),
                "the Agent Host is busy; the guard retries while it is idle"
            );
        }
        let mut errors = summary.errors;
        let lock_failures = self.lock_roots(&roots, cancel).await;
        if cancel.is_cancelled() {
            return None;
        }
        self.roots = self
            .locks
            .iter()
            .map(|(root, _)| root.clone())
            .collect::<Vec<_>>();
        let mut active = !self.roots.is_empty() && lock_failures.is_empty();
        for root in self.roots.clone() {
            if cancel.is_cancelled() {
                return None;
            }
            let endpoint = endpoint_for_root(&root);
            if self
                .placeholders
                .get(&endpoint)
                .is_some_and(|placeholder| !placeholder.is_finished())
            {
                continue;
            }
            if let Some(placeholder) = self.placeholders.remove(&endpoint) {
                if let Err(error) = placeholder.stop().await {
                    active = false;
                    errors.push((endpoint.clone(), error.to_string()));
                }
            }
            if cancel.is_cancelled() {
                return None;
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
        Some(BypassOutcome {
            busy: !summary.busy.is_empty(),
            active,
            error: self.last_error.clone(),
            missing_roots: lock_failures.len(),
        })
    }

    pub(super) async fn stop(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        for (endpoint, placeholder) in self.placeholders.drain() {
            if let Err(error) = placeholder.stop().await {
                errors.push(format!("{}: {error}", endpoint.display()));
            }
        }
        for (root, mut connection) in self.locks.drain(..) {
            if let Err(error) = sqlx::query("ROLLBACK").execute(&mut connection).await {
                errors.push(format!("{}: rollback failed: {error}", root.display()));
            }
            if let Err(error) = connection.close().await {
                errors.push(format!("{}: close failed: {error}", root.display()));
            }
        }
        self.roots.clear();
        self.expected_roots.clear();
        self.missing_roots.clear();
        self.endpoints.clear();
        self.backend_url = None;
        self.backend_read_at = None;
        self.backend_error = None;
        self.last_error = None;
        self.discovery_error = None;
        self.release_error = errors.first().cloned();
        errors
    }

    async fn refresh_backend_url(&mut self) -> Option<String> {
        let refresh = match self.backend_read_at {
            None => true,
            Some(read_at) => read_at.elapsed() >= BACKEND_URL_REFRESH,
        };
        if refresh {
            match cursor_backend_url().await {
                Ok(url) => {
                    self.backend_url = url;
                    self.backend_error = None;
                }
                Err(error) => {
                    self.backend_url = None;
                    self.backend_error = Some(error.to_string());
                }
            }
            self.backend_read_at = Some(Instant::now());
        }
        self.backend_url.clone()
    }

    async fn lock_roots(
        &mut self,
        roots: &[PathBuf],
        cancel: &CancellationToken,
    ) -> Vec<(PathBuf, String)> {
        let mut failures = Vec::new();
        for root in roots {
            if cancel.is_cancelled() {
                break;
            }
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
        let dir = crate::store::testing::TestTempDir::new("agent-host");
        let root = dir.path();
        let _first = lock_root(root).await.unwrap();
        assert!(lock_root(root).await.is_err());
    }

    #[test]
    fn enforcement_errors_take_precedence_over_discovery_errors() {
        let mut plan = BypassPlan::new();
        plan.discovery_error = Some("discovery".into());
        plan.last_error = Some("enforcement".into());
        assert_eq!(plan.last_error(), Some("enforcement"));
        plan.release_error = Some("release".into());
        assert_eq!(plan.last_error(), Some("release"));
    }
}
