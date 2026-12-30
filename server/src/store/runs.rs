//! Persists Run ownership, status, and provider call progress.
use sqlx::Row;

use crate::{
    model::{CheckpointId, ConversationId, PreparedRun, RunId, RunKind, Usage},
    Error, Result,
};

use super::{now_ms, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Completed,
    Cancelled,
    Interrupted,
    Failed,
}

impl RunStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimedRun {
    pub run_id: RunId,
    pub conversation_id: ConversationId,
    pub head_checkpoint_id: CheckpointId,
    pub replaced_run_id: Option<RunId>,
}

impl Store {
    /// Finalizes work left by a previous process, before the server can accept new runs.
    pub(crate) async fn recover_interrupted_runs(&self) -> Result<(u64, u64, u64)> {
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let now = now_ms();
        let status = RunStatus::Interrupted.as_str();
        let reason = "interrupted by server restart";
        sqlx::query(
            "UPDATE conversations SET active_run_id = NULL, updated_at_ms = ?
             WHERE active_run_id IN (SELECT run_id FROM runs WHERE status = 'running')",
        )
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let runs = sqlx::query(
            "UPDATE runs SET status = ?, updated_at_ms = ?, failure_category = ?, failure_summary = ?
             WHERE status = 'running'",
        )
        .bind(status)
        .bind(now)
        .bind(status)
        .bind(reason)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // Calls can outlive their Run or have no Run at all (for example, model tests).
        let calls = sqlx::query(
            "UPDATE llm_calls SET status = ?, finished_at_ms = ?, error_kind = ?, error_message = ?
             WHERE status = 'running'",
        )
        .bind(status)
        .bind(now)
        .bind(status)
        .bind(reason)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let official_calls = sqlx::query(
            "UPDATE cursor_official_calls SET status = ?, finished_at_ms = ?, error_message = ?
             WHERE status = 'running'",
        )
        .bind(status)
        .bind(now)
        .bind(reason)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        session.committed();
        Ok((runs, calls, official_calls))
    }

    pub async fn claim_run(&self, prepared: &PreparedRun) -> Result<ClaimedRun> {
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let now = now_ms();
        Self::ensure_conversation_tx(&mut tx, &prepared.conversation_id).await?;
        let belongs: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM conversation_checkpoints
                WHERE checkpoint_id = ? AND conversation_id = ?
             )",
        )
        .bind(prepared.base_checkpoint_id.0)
        .bind(prepared.conversation_id.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if !belongs {
            return Err(Error::Store(format!(
                "base checkpoint {} does not belong to conversation {}",
                prepared.base_checkpoint_id, prepared.conversation_id
            )));
        }

        let replaced: Option<String> =
            sqlx::query_scalar("SELECT active_run_id FROM conversations WHERE conversation_id = ?")
                .bind(prepared.conversation_id.as_str())
                .fetch_one(&mut *tx)
                .await?;
        if let Some(replaced) = replaced.as_deref() {
            if replaced != prepared.run_id.as_str() {
                sqlx::query(
                    "UPDATE runs SET status = 'cancelled', updated_at_ms = ?
                     WHERE run_id = ? AND status = 'running'",
                )
                .bind(now)
                .bind(replaced)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE llm_calls SET status = 'cancelled', finished_at_ms = ?,
                     duration_ms = MAX(0, ? - created_at_ms)
                     WHERE run_id = ? AND status = 'running'",
                )
                .bind(now)
                .bind(now)
                .bind(replaced)
                .execute(&mut *tx)
                .await?;
            }
        }

        let (parent_run_id, parent_tool_call_id, run_kind, subagent_kind) =
            run_kind_columns(&prepared.kind);
        sqlx::query(
            "INSERT INTO runs
             (run_id, cursor_request_id, conversation_id, base_checkpoint_id, head_checkpoint_id,
              parent_run_id, parent_tool_call_id, run_kind, subagent_kind,
              status, created_at_ms, updated_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'running', ?, ?)",
        )
        .bind(prepared.run_id.as_str())
        .bind(prepared.cursor_request_id.as_deref())
        .bind(prepared.conversation_id.as_str())
        .bind(prepared.base_checkpoint_id.0)
        .bind(prepared.base_checkpoint_id.0)
        .bind(parent_run_id)
        .bind(parent_tool_call_id)
        .bind(run_kind)
        .bind(subagent_kind)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE conversations
             SET current_checkpoint_id = ?, active_run_id = ?, updated_at_ms = ?
             WHERE conversation_id = ?",
        )
        .bind(prepared.base_checkpoint_id.0)
        .bind(prepared.run_id.as_str())
        .bind(now)
        .bind(prepared.conversation_id.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        session.committed();
        Ok(ClaimedRun {
            run_id: prepared.run_id.clone(),
            conversation_id: prepared.conversation_id.clone(),
            head_checkpoint_id: prepared.base_checkpoint_id,
            replaced_run_id: replaced
                .filter(|run| run != prepared.run_id.as_str())
                .map(RunId),
        })
    }

    pub async fn active_run_for_cursor_request(
        &self,
        cursor_request_id: &str,
    ) -> Result<Option<RunId>> {
        self.run_id_for_cursor_request(cursor_request_id, Some("running"))
            .await
    }

    pub async fn latest_run_for_cursor_request(
        &self,
        cursor_request_id: &str,
    ) -> Result<Option<RunId>> {
        self.run_id_for_cursor_request(cursor_request_id, None)
            .await
    }

    async fn run_id_for_cursor_request(
        &self,
        cursor_request_id: &str,
        status: Option<&str>,
    ) -> Result<Option<RunId>> {
        let sql = if status.is_some() {
            "SELECT run_id FROM runs
             WHERE cursor_request_id = ? AND status = ?
             ORDER BY created_at_ms DESC
             LIMIT 1"
        } else {
            "SELECT run_id FROM runs
             WHERE cursor_request_id = ?
             ORDER BY created_at_ms DESC
             LIMIT 1"
        };
        let mut query = sqlx::query_scalar::<_, String>(sql).bind(cursor_request_id);
        if let Some(status) = status {
            query = query.bind(status);
        }
        let run_id = query.fetch_optional(&self.pool).await?;
        Ok(run_id.map(RunId))
    }

    pub async fn begin_provider_call(&self, run_id: &RunId) -> Result<u64> {
        let _write = self.writes.lock().await;
        let index: Option<i64> = sqlx::query_scalar(
            "UPDATE runs SET provider_call_index = provider_call_index + 1, updated_at_ms = ?
             WHERE run_id = ? AND status = 'running'
             RETURNING provider_call_index",
        )
        .bind(now_ms())
        .bind(run_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        index
            .map(|index| index as u64)
            .ok_or_else(|| Error::Store(format!("run is not active: {run_id}")))
    }

    pub async fn finish_run(
        &self,
        run_id: &RunId,
        status: RunStatus,
        usage: Option<Usage>,
        failure: Option<(&str, &str)>,
    ) -> Result<bool> {
        let usage_json = serde_json::to_string(&usage)?;
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let row = sqlx::query(
            "SELECT conversation_id, status, failure_category, failure_summary
             FROM runs WHERE run_id = ?",
        )
        .bind(run_id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(Error::RunNotFound(run_id.to_string()));
        };
        let conversation_id: String = row.get("conversation_id");
        let current_status: String = row.get("status");
        let (requested_category, requested_summary) = failure.unzip();
        let terminal_status = if current_status == "running" {
            status.as_str()
        } else {
            current_status.as_str()
        };
        let stored_category: Option<String> = row.get("failure_category");
        let stored_summary: Option<String> = row.get("failure_summary");
        let (category, summary) = if current_status == "running" {
            (requested_category, requested_summary)
        } else {
            (stored_category.as_deref(), stored_summary.as_deref())
        };
        let now = now_ms();
        sqlx::query(
            "UPDATE runs SET status = ?, turn_usage_json = ?, failure_category = ?,
             failure_summary = ?, updated_at_ms = ?
             WHERE run_id = ? AND status = 'running'",
        )
        .bind(status.as_str())
        .bind(usage_json)
        .bind(category)
        .bind(summary)
        .bind(now)
        .bind(run_id.as_str())
        .execute(&mut *tx)
        .await?;
        let (call_status, call_error_kind, call_error_message) = match terminal_status {
            "cancelled" => ("cancelled", None, None),
            "interrupted" => ("interrupted", category, summary),
            "failed" => ("error", category, summary),
            "completed" => (
                "error",
                Some("internal"),
                Some("Run completed before LLM call reached a terminal state"),
            ),
            value => {
                return Err(Error::Store(format!(
                    "cannot finish LLM calls for non-terminal Run status: {value}"
                )))
            }
        };
        sqlx::query(
            "UPDATE llm_calls SET status = ?, finished_at_ms = ?,
             duration_ms = MAX(0, ? - created_at_ms), error_kind = ?, error_message = ?
             WHERE run_id = ? AND status = 'running'",
        )
        .bind(call_status)
        .bind(now)
        .bind(now)
        .bind(call_error_kind)
        .bind(call_error_message)
        .bind(run_id.as_str())
        .execute(&mut *tx)
        .await?;
        let released = sqlx::query(
            "UPDATE conversations SET active_run_id = NULL, updated_at_ms = ?
             WHERE conversation_id = ? AND active_run_id = ?",
        )
        .bind(now)
        .bind(conversation_id)
        .bind(run_id.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        session.committed();
        Ok(released)
    }
}

fn run_kind_columns(kind: &RunKind) -> (Option<&str>, Option<&str>, &'static str, Option<String>) {
    match kind {
        RunKind::Root => (None, None, "root", None),
        RunKind::Subagent {
            parent_run_id,
            parent_tool_call_id,
            kind,
            ..
        } => (
            parent_run_id.as_ref().map(RunId::as_str),
            parent_tool_call_id.as_deref(),
            "subagent",
            kind.as_ref().map(|kind| match kind {
                crate::model::SubagentKind::GeneralPurpose => "generalPurpose".into(),
                crate::model::SubagentKind::Named(name) => name.clone(),
            }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn crashed_store() -> (crate::store::testing::TempDbDir, String, i64) {
        let dir = crate::store::testing::TempDbDir::new();
        let url = format!("sqlite://{}", dir.path().join("runs.db").display());
        let store = Store::connect(&url).await.unwrap();
        let conversation = ConversationId("conversation".into());
        let checkpoint = store.import_checkpoint(&conversation, &[]).await.unwrap().0;
        for (id, status) in [
            ("active", "running"),
            ("unowned", "running"),
            ("done", "completed"),
            ("failed", "failed"),
        ] {
            sqlx::query(
                "INSERT INTO runs (run_id, conversation_id, cursor_request_id, base_checkpoint_id,
                    head_checkpoint_id, run_kind, status, created_at_ms, updated_at_ms,
                    failure_category, failure_summary)
                 VALUES (?, 'conversation', ?, ?, ?, 'root', ?, 1, 2, 'previous', 'previous summary')",
            )
            .bind(id)
            .bind(id)
            .bind(checkpoint)
            .bind(checkpoint)
            .bind(status)
            .execute(store.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "UPDATE conversations SET current_checkpoint_id = ?, active_run_id = 'active'
             WHERE conversation_id = 'conversation'",
        )
        .bind(checkpoint)
        .execute(store.pool())
        .await
        .unwrap();
        for (id, run, status, finished) in [
            ("attached", "active", "running", None),
            ("orphan", "missing-run", "running", None),
            ("done", "active", "completed", Some(3_i64)),
            ("failed", "failed", "error", Some(4)),
        ] {
            sqlx::query(
                "INSERT INTO llm_calls (call_id, run_id, conversation_id, provider_call_index,
                    provider_type, provider_url, request_type, request_url, model_id, display_name,
                    status, created_at_ms, finished_at_ms, input_tokens, message_count, tool_count,
                    error_kind, error_message)
                 VALUES (?, ?, 'conversation', 0, 'openai_chat', '', 'openai_chat', '', 'test',
                    'test', ?, 1, ?, 123, 0, 0, 'previous', 'previous error')",
            )
            .bind(id)
            .bind(run)
            .bind(status)
            .bind(finished)
            .execute(store.pool())
            .await
            .unwrap();
        }
        store.pool().close().await;
        (dir, url, checkpoint)
    }

    #[tokio::test]
    async fn restart_settles_every_running_record_without_changing_terminal_records() {
        let (_dir, url, checkpoint) = crashed_store().await;
        let store = Store::connect(&url).await.unwrap();
        let before = now_ms();
        assert_eq!(store.recover_interrupted_runs().await.unwrap(), (2, 2, 0));
        let after = now_ms();

        let runs = sqlx::query(
            "SELECT run_id, status, updated_at_ms, failure_category, failure_summary, head_checkpoint_id
             FROM runs",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        for row in runs {
            let (status, time, category, summary) = match row.get::<&str, _>("run_id") {
                "done" => ("completed", 2..=2, "previous", "previous summary"),
                "failed" => ("failed", 2..=2, "previous", "previous summary"),
                _ => (
                    "interrupted",
                    before..=after,
                    "interrupted",
                    "interrupted by server restart",
                ),
            };
            assert_eq!(row.get::<&str, _>("status"), status);
            assert!(time.contains(&row.get::<i64, _>("updated_at_ms")));
            assert_eq!(row.get::<&str, _>("failure_category"), category);
            assert_eq!(row.get::<&str, _>("failure_summary"), summary);
            assert_eq!(row.get::<i64, _>("head_checkpoint_id"), checkpoint);
        }

        let calls = sqlx::query(
            "SELECT call_id, status, finished_at_ms, error_kind, error_message, input_tokens FROM llm_calls",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        for row in calls {
            let (status, time, kind, message) = match row.get::<&str, _>("call_id") {
                "done" => ("completed", 3..=3, "previous", "previous error"),
                "failed" => ("error", 4..=4, "previous", "previous error"),
                _ => (
                    "interrupted",
                    before..=after,
                    "interrupted",
                    "interrupted by server restart",
                ),
            };
            assert_eq!(row.get::<&str, _>("status"), status);
            assert!(time.contains(&row.get::<i64, _>("finished_at_ms")));
            assert_eq!(row.get::<&str, _>("error_kind"), kind);
            assert_eq!(row.get::<&str, _>("error_message"), message);
            assert_eq!(row.get::<i64, _>("input_tokens"), 123);
        }

        let pointers: (Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT active_run_id, current_checkpoint_id FROM conversations WHERE conversation_id = 'conversation'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(pointers, (None, Some(checkpoint)));
        assert_eq!(
            store.active_run_for_cursor_request("active").await.unwrap(),
            None
        );
        assert_eq!(store.recover_interrupted_runs().await.unwrap(), (0, 0, 0));
    }

    #[tokio::test]
    async fn failed_recovery_does_not_commit_a_partial_state_change() {
        let (_dir, url, _) = crashed_store().await;
        let store = Store::connect(&url).await.unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_call_recovery BEFORE UPDATE ON llm_calls
             BEGIN SELECT RAISE(ABORT, 'injected call update failure'); END",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let error = store.recover_interrupted_runs().await.unwrap_err();
        assert!(error.to_string().contains("injected call update failure"));
        let state: (i64, i64, Option<String>) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM runs WHERE status = 'running'),
                    (SELECT COUNT(*) FROM llm_calls WHERE status = 'running'),
                    (SELECT active_run_id FROM conversations WHERE conversation_id = 'conversation')",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(state, (2, 2, Some("active".into())));
        sqlx::query("DROP TRIGGER reject_call_recovery")
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(store.recover_interrupted_runs().await.unwrap(), (2, 2, 0));
    }

    #[tokio::test]
    async fn failed_official_summary_recovery_rolls_back_runs_and_calls() {
        let (_dir, url, _) = crashed_store().await;
        let store = Store::connect(&url).await.unwrap();
        sqlx::query(
            "INSERT INTO cursor_official_calls(
                request_id, attempt_id, status, received_at_ms
             ) VALUES ('official', 1, 'running', 1)",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_official_recovery BEFORE UPDATE ON cursor_official_calls
             BEGIN SELECT RAISE(ABORT, 'injected official update failure'); END",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let error = store.recover_interrupted_runs().await.unwrap_err();
        assert!(error
            .to_string()
            .contains("injected official update failure"));
        let state: (i64, i64, i64, Option<String>) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM runs WHERE status = 'running'),
                    (SELECT COUNT(*) FROM llm_calls WHERE status = 'running'),
                    (SELECT COUNT(*) FROM cursor_official_calls WHERE status = 'running'),
                    (SELECT active_run_id FROM conversations WHERE conversation_id = 'conversation')",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(state, (2, 2, 1, Some("active".into())));
        sqlx::query("DROP TRIGGER reject_official_recovery")
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(store.recover_interrupted_runs().await.unwrap(), (2, 2, 1));
    }
}
