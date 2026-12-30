//! Persists always-on summaries of Cursor official upstream runs.

use crate::{model::ErrorTextRedactor, Result};

use super::Store;

#[cfg(test)]
use super::now_ms;

/// Agent identity snapshot persisted with an official call summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OfficialCallAgent<'a> {
    pub run_kind: Option<&'a str>,
    pub subagent_kind: Option<&'a str>,
}

impl<'a> OfficialCallAgent<'a> {
    pub(crate) const fn new(run_kind: Option<&'a str>, subagent_kind: Option<&'a str>) -> Self {
        Self {
            run_kind,
            subagent_kind,
        }
    }
}

/// Start metadata for one official call summary row.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OfficialCallStart<'a> {
    pub request_id: &'a str,
    pub attempt: i64,
    pub conversation_id: Option<&'a str>,
    pub model_id: Option<&'a str>,
    pub agent: OfficialCallAgent<'a>,
    pub request_bytes: i64,
    pub received_at_ms: i64,
}

struct OfficialCallTerminal<'a> {
    http_status: Option<u16>,
    error_message: Option<&'a str>,
    response_bytes: i64,
    response_event_count: i64,
    at_ms: i64,
}

impl Store {
    /// Opens one summary when a run routes upstream. A repeated start for the
    /// same id replaces the previous attempt with fresh running counters.
    #[cfg(test)]
    pub(crate) async fn start_official_call(
        &self,
        request_id: &str,
        attempt: i64,
        conversation_id: Option<&str>,
        model_id: Option<&str>,
        agent: OfficialCallAgent<'_>,
        request_bytes: i64,
    ) -> Result<()> {
        self.start_official_call_at(OfficialCallStart {
            request_id,
            attempt,
            conversation_id,
            model_id,
            agent,
            request_bytes,
            received_at_ms: now_ms(),
        })
        .await
    }

    pub(crate) async fn start_official_call_at(&self, call: OfficialCallStart<'_>) -> Result<()> {
        let OfficialCallStart {
            request_id,
            attempt,
            conversation_id,
            model_id,
            agent,
            request_bytes,
            received_at_ms,
        } = call;
        let _write = self.writes.lock().await;
        sqlx::query(
            "INSERT INTO cursor_official_calls(
                request_id, attempt_id, conversation_id, model_id,
                run_kind, subagent_kind,
                status, request_bytes, received_at_ms
             ) VALUES (?, ?, ?, ?, ?, ?, 'running', ?, ?)
             ON CONFLICT(request_id) DO UPDATE SET
                attempt_id = excluded.attempt_id,
                conversation_id = excluded.conversation_id,
                model_id = excluded.model_id,
                run_kind = excluded.run_kind,
                subagent_kind = excluded.subagent_kind,
                status = 'running',
                request_bytes = excluded.request_bytes,
                response_bytes = 0,
                response_event_count = 0,
                http_status = NULL,
                received_at_ms = excluded.received_at_ms,
                first_response_at_ms = NULL,
                finished_at_ms = NULL,
                error_message = NULL",
        )
        .bind(request_id)
        .bind(attempt)
        .bind(conversation_id)
        .bind(model_id)
        .bind(agent.run_kind)
        .bind(agent.subagent_kind)
        .bind(request_bytes.max(0))
        .bind(received_at_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Records the headers of the RunSSE response without reopening a finished run.
    #[cfg(test)]
    pub(crate) async fn start_official_call_response(
        &self,
        request_id: &str,
        attempt: i64,
        http_status: u16,
    ) -> Result<()> {
        self.start_official_call_response_at(request_id, attempt, http_status, now_ms())
            .await
    }

    pub(crate) async fn start_official_call_response_at(
        &self,
        request_id: &str,
        attempt: i64,
        http_status: u16,
        at_ms: i64,
    ) -> Result<()> {
        let _write = self.writes.lock().await;
        sqlx::query(
            "UPDATE cursor_official_calls
             SET http_status = ?, first_response_at_ms = COALESCE(first_response_at_ms, ?)
             WHERE request_id = ? AND attempt_id = ? AND status = 'running'",
        )
        .bind(http_status as i64)
        .bind(at_ms)
        .bind(request_id)
        .bind(attempt)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Marks a routed run that never reached a RunSSE stream. A failure that
    /// carries an upstream HTTP status records when that response arrived;
    /// failures without a status leave the first-response time unset.
    #[cfg(test)]
    pub(crate) async fn fail_official_call(
        &self,
        request_id: &str,
        attempt: i64,
        http_status: Option<u16>,
        error_message: &str,
    ) -> Result<()> {
        self.fail_official_call_at(request_id, attempt, http_status, error_message, now_ms())
            .await
    }

    pub(crate) async fn fail_official_call_at(
        &self,
        request_id: &str,
        attempt: i64,
        http_status: Option<u16>,
        error_message: &str,
        at_ms: i64,
    ) -> Result<()> {
        self.terminal_official_call_at(
            request_id,
            attempt,
            OfficialCallTerminal {
                http_status,
                error_message: Some(error_message),
                response_bytes: 0,
                response_event_count: 0,
                at_ms,
            },
        )
        .await
    }

    /// Finalizes a RunSSE stream with the sizes observed in memory.
    #[cfg(test)]
    pub(crate) async fn finish_official_call(
        &self,
        request_id: &str,
        attempt: i64,
        error_message: Option<&str>,
        response_bytes: i64,
        response_event_count: i64,
    ) -> Result<()> {
        self.finish_official_call_at(
            request_id,
            attempt,
            error_message,
            response_bytes,
            response_event_count,
            now_ms(),
        )
        .await
    }

    pub(crate) async fn finish_official_call_at(
        &self,
        request_id: &str,
        attempt: i64,
        error_message: Option<&str>,
        response_bytes: i64,
        response_event_count: i64,
        at_ms: i64,
    ) -> Result<()> {
        self.terminal_official_call_at(
            request_id,
            attempt,
            OfficialCallTerminal {
                http_status: None,
                error_message,
                response_bytes,
                response_event_count,
                at_ms,
            },
        )
        .await
    }

    async fn terminal_official_call_at(
        &self,
        request_id: &str,
        attempt: i64,
        terminal: OfficialCallTerminal<'_>,
    ) -> Result<()> {
        let _write = self.writes.lock().await;
        let error_message = terminal
            .error_message
            .map(|message| ErrorTextRedactor::default().redact(message));
        sqlx::query(
            "UPDATE cursor_official_calls
             SET status = ?1,
                 http_status = COALESCE(?2, http_status),
                 first_response_at_ms = CASE WHEN ?2 IS NOT NULL
                     THEN COALESCE(first_response_at_ms, ?3) ELSE first_response_at_ms END,
                 finished_at_ms = ?3,
                 error_message = ?4,
                 response_bytes = response_bytes + ?5,
                 response_event_count = response_event_count + ?6
             WHERE request_id = ?7 AND attempt_id = ?8 AND status = 'running'",
        )
        .bind(if error_message.is_some() {
            "error"
        } else {
            "completed"
        })
        .bind(terminal.http_status.map(|status| status as i64))
        .bind(terminal.at_ms)
        .bind(error_message.as_deref())
        .bind(terminal.response_bytes.max(0))
        .bind(terminal.response_event_count.max(0))
        .bind(request_id)
        .bind(attempt)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// One ordered summary persistence step for the official-call writer.
pub(crate) enum OfficialCallWrite {
    Start {
        request_id: String,
        attempt: i64,
        conversation_id: Option<String>,
        model_id: Option<String>,
        run_kind: Option<String>,
        subagent_kind: Option<String>,
        request_bytes: i64,
        at_ms: i64,
    },
    Response {
        request_id: String,
        attempt: i64,
        http_status: u16,
        at_ms: i64,
    },
    Fail {
        request_id: String,
        attempt: i64,
        http_status: Option<u16>,
        error_message: String,
        at_ms: i64,
    },
    Finish {
        request_id: String,
        attempt: i64,
        error_message: Option<String>,
        response_bytes: i64,
        response_event_count: i64,
        at_ms: i64,
    },
    Flush(tokio::sync::oneshot::Sender<()>),
}

impl OfficialCallWrite {
    pub(crate) fn request_id(&self) -> &str {
        match self {
            Self::Start { request_id, .. }
            | Self::Response { request_id, .. }
            | Self::Fail { request_id, .. }
            | Self::Finish { request_id, .. } => request_id,
            Self::Flush(_) => "official-call-flush",
        }
    }

    pub(crate) async fn execute(&self, store: &Store) -> Result<()> {
        match self {
            Self::Start {
                request_id,
                attempt,
                conversation_id,
                model_id,
                run_kind,
                subagent_kind,
                request_bytes,
                at_ms,
            } => {
                store
                    .start_official_call_at(OfficialCallStart {
                        request_id,
                        attempt: *attempt,
                        conversation_id: conversation_id.as_deref(),
                        model_id: model_id.as_deref(),
                        agent: OfficialCallAgent::new(
                            run_kind.as_deref(),
                            subagent_kind.as_deref(),
                        ),
                        request_bytes: *request_bytes,
                        received_at_ms: *at_ms,
                    })
                    .await
            }
            Self::Response {
                request_id,
                attempt,
                http_status,
                at_ms,
            } => {
                store
                    .start_official_call_response_at(request_id, *attempt, *http_status, *at_ms)
                    .await
            }
            Self::Fail {
                request_id,
                attempt,
                http_status,
                error_message,
                at_ms,
            } => {
                store
                    .fail_official_call_at(
                        request_id,
                        *attempt,
                        *http_status,
                        error_message,
                        *at_ms,
                    )
                    .await
            }
            Self::Finish {
                request_id,
                attempt,
                error_message,
                response_bytes,
                response_event_count,
                at_ms,
            } => {
                store
                    .finish_official_call_at(
                        request_id,
                        *attempt,
                        error_message.as_deref(),
                        *response_bytes,
                        *response_event_count,
                        *at_ms,
                    )
                    .await
            }
            Self::Flush(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::OfficialCallAgent;
    #[tokio::test]
    async fn summary_records_response_and_terminal_counts_for_its_attempt() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        store
            .start_official_call(
                "request",
                7,
                Some("conversation"),
                Some("model"),
                OfficialCallAgent::new(Some("root"), None),
                12,
            )
            .await
            .unwrap();
        store
            .start_official_call_response("request", 7, 200)
            .await
            .unwrap();
        store
            .finish_official_call("request", 7, None, 34, 2)
            .await
            .unwrap();
        let row = crate::store::testing::official_summary(&store, "request").await;
        assert_eq!(row.attempt_id, 7);
        assert_eq!(row.status, "completed");
        assert_eq!(row.conversation_id.as_deref(), Some("conversation"));
        assert_eq!(row.model_id.as_deref(), Some("model"));
        assert_eq!(row.run_kind.as_deref(), Some("root"));
        assert_eq!(row.subagent_kind, None);
        assert_eq!(row.request_bytes, 12);
        assert_eq!(row.response_bytes, 34);
        assert_eq!(row.response_event_count, 2);
        assert_eq!(row.http_status, Some(200));
        assert!(row.finished_at_ms.is_some());
        assert_eq!(row.error_message, None);
    }

    #[tokio::test]
    async fn stale_attempt_terminal_does_not_overwrite_a_newer_attempt() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        store
            .start_official_call(
                "reused",
                1,
                Some("old"),
                Some("model-a"),
                OfficialCallAgent::new(Some("subagent"), Some("reviewer")),
                5,
            )
            .await
            .unwrap();
        store
            .fail_official_call("reused", 1, None, "old failed")
            .await
            .unwrap();
        store
            .start_official_call(
                "reused",
                2,
                Some("new"),
                Some("model-b"),
                OfficialCallAgent::new(Some("root"), None),
                8,
            )
            .await
            .unwrap();
        store
            .finish_official_call("reused", 1, None, 5, 1)
            .await
            .unwrap();
        store
            .start_official_call_response("reused", 1, 500)
            .await
            .unwrap();
        let row = crate::store::testing::official_summary(&store, "reused").await;
        assert_eq!(row.attempt_id, 2);
        assert_eq!(row.status, "running");
        assert_eq!(row.conversation_id.as_deref(), Some("new"));
        assert_eq!(row.run_kind.as_deref(), Some("root"));
        assert_eq!(row.subagent_kind, None);
        assert_eq!(row.request_bytes, 8);
        assert_eq!(row.response_bytes, 0);
        assert_eq!(row.response_event_count, 0);
        assert_eq!(row.http_status, None);
    }

    #[tokio::test]
    async fn failed_response_records_http_status_and_first_response_time() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        store
            .start_official_call_at(super::OfficialCallStart {
                request_id: "failed",
                attempt: 3,
                conversation_id: None,
                model_id: Some("model"),
                agent: super::OfficialCallAgent::new(Some("root"), None),
                request_bytes: 9,
                received_at_ms: 100,
            })
            .await
            .unwrap();
        store
            .fail_official_call_at("failed", 3, Some(502), "upstream returned HTTP 502", 120)
            .await
            .unwrap();
        let row = crate::store::testing::official_summary(&store, "failed").await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.error_message.as_deref(),
            Some("upstream returned HTTP 502")
        );
        assert_eq!(row.http_status, Some(502));
        assert_eq!(row.received_at_ms, 100);
        assert_eq!(row.first_response_at_ms, Some(120));
        assert_eq!(row.finished_at_ms, Some(120));
    }

    #[tokio::test]
    async fn failed_write_redacts_credentials_and_query_bearing_urls() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        store
            .start_official_call_at(super::OfficialCallStart {
                request_id: "failed-write",
                attempt: 4,
                conversation_id: None,
                model_id: Some("model"),
                agent: super::OfficialCallAgent::new(Some("root"), None),
                request_bytes: 9,
                received_at_ms: 100,
            })
            .await
            .unwrap();
        super::OfficialCallWrite::Fail {
            request_id: "failed-write".into(),
            attempt: 4,
            http_status: None,
            error_message: "request to https://api.example.test/v1?sig=fixture-query-secret failed with Bearer fixture-bearer-token".into(),
            at_ms: 120,
        }
        .execute(&store)
        .await
        .unwrap();
        let row = crate::store::testing::official_summary(&store, "failed-write").await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.error_message.as_deref(),
            Some("request to [redacted] failed with [redacted]")
        );
    }
}
