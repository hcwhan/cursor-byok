//! Provides SQLite fixtures and the database directory guard for tests.

use std::path::Path;

pub use test_support::TestTempDir;

#[cfg(test)]
use super::Store;

/// A database directory under `<system temp>/cursor-byok/test/.tmp-db-*`.
pub struct TempDbDir(TestTempDir);

impl TempDbDir {
    pub fn new() -> Self {
        Self(TestTempDir::new("db"))
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Default for TempDbDir {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct OfficialSummarySnapshot {
    pub attempt_id: i64,
    pub status: String,
    pub conversation_id: Option<String>,
    pub model_id: Option<String>,
    pub run_kind: Option<String>,
    pub subagent_kind: Option<String>,
    pub request_bytes: i64,
    pub response_bytes: i64,
    pub response_event_count: i64,
    pub http_status: Option<i64>,
    pub received_at_ms: i64,
    pub first_response_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    pub error_message: Option<String>,
}

#[cfg(test)]
pub(crate) async fn temp_store() -> (TempDbDir, Store) {
    let directory = TempDbDir::new();
    let url = format!("sqlite://{}", directory.path().join("test.db").display());
    let store = Store::connect(&url).await.unwrap();
    (directory, store)
}

#[cfg(test)]
pub(crate) async fn fetch_official_summary(
    store: &Store,
    request_id: &str,
) -> Option<OfficialSummarySnapshot> {
    sqlx::query_as(
        "SELECT attempt_id, status, conversation_id, model_id, run_kind, subagent_kind,
                request_bytes, response_bytes, response_event_count, http_status,
                received_at_ms, first_response_at_ms, finished_at_ms, error_message
         FROM cursor_official_calls WHERE request_id = ?",
    )
    .bind(request_id)
    .fetch_optional(store.pool())
    .await
    .unwrap()
}

#[cfg(test)]
pub(crate) async fn official_summary(store: &Store, request_id: &str) -> OfficialSummarySnapshot {
    fetch_official_summary(store, request_id)
        .await
        .expect("official summary row must exist")
}

#[cfg(test)]
pub(crate) async fn wait_for_official_summary(
    store: &Store,
    request_id: &str,
) -> OfficialSummarySnapshot {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(row) = fetch_official_summary(store, request_id).await {
                if row.status != "running" {
                    return row;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("official summary {request_id} stayed running"))
}
