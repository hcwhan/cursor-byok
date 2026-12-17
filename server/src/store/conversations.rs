//! Creates, loads, and updates Conversations.
use sqlx::{Row, SqliteConnection};

use crate::{
    model::{CheckpointId, Conversation, ConversationId, RunId},
    Error, Result,
};

use super::{now_ms, Store};

impl Store {
    pub async fn conversation(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Option<Conversation>> {
        let row = sqlx::query(
            "SELECT current_checkpoint_id, active_run_id
             FROM conversations WHERE conversation_id = ?",
        )
        .bind(conversation_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| Conversation {
            conversation_id: conversation_id.clone(),
            current_checkpoint_id: CheckpointId(row.get(0)),
            active_run_id: row.get::<Option<String>, _>(1).map(RunId),
        }))
    }

    /// The model last called for a conversation: its id, and its name for people.
    pub async fn last_model(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Option<(String, String)>> {
        Ok(sqlx::query_as(
            "SELECT model_id, display_name FROM llm_calls
             WHERE conversation_id = ? AND call_id NOT LIKE '%:vision'
             ORDER BY created_at_ms DESC, rowid DESC LIMIT 1",
        )
        .bind(conversation_id.as_str())
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The model hash of the last non-cancelled non-vision call for a
    /// conversation, used to detect BYOK <-> Antigravity ACP switches on both
    /// local (native) and remote (proxy) paths.
    pub async fn last_model_hash(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT model_hash FROM llm_calls
             WHERE conversation_id = ? AND call_id NOT LIKE '%:vision' AND status != 'cancelled'
             ORDER BY created_at_ms DESC, rowid DESC LIMIT 1",
        )
        .bind(conversation_id.as_str())
        .fetch_optional(&self.pool)
        .await?)
    }

    pub(crate) async fn ensure_conversation_tx(
        tx: &mut SqliteConnection,
        conversation_id: &ConversationId,
    ) -> Result<CheckpointId> {
        sqlx::query(
            "INSERT OR IGNORE INTO conversations(conversation_id, updated_at_ms) VALUES (?, ?)",
        )
        .bind(conversation_id.as_str())
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;

        let current: Option<i64> = sqlx::query_scalar(
            "SELECT current_checkpoint_id FROM conversations WHERE conversation_id = ?",
        )
        .bind(conversation_id.as_str())
        .fetch_one(&mut *tx)
        .await?;
        let had_current_pointer = current.is_some();
        if let Some(current) = current {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                     SELECT 1 FROM conversation_checkpoints
                     WHERE checkpoint_id = ? AND conversation_id = ?
                 )",
            )
            .bind(current)
            .bind(conversation_id.as_str())
            .fetch_one(&mut *tx)
            .await?;
            if exists {
                return Ok(CheckpointId(current));
            }
        }

        // Pruning can remove the checkpoints behind a conversation head while
        // the pointer stays behind. Without any checkpoints, start from a
        // fresh root. Surviving checkpoints with an invalid head pointer are
        // an inconsistent lineage: picking one would silently drop history,
        // so report it instead.
        let has_checkpoints: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM conversation_checkpoints WHERE conversation_id = ?)",
        )
        .bind(conversation_id.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if has_checkpoints {
            return Err(Error::Store(format!(
                "conversation {conversation_id} has checkpoints but no valid current checkpoint pointer"
            )));
        }
        let digest = super::checkpoints::message_digest(&[])?;
        let checkpoint = sqlx::query(
            "INSERT INTO conversation_checkpoints
             (conversation_id, parent_checkpoint_id, state_digest, created_at_ms)
             VALUES (?, NULL, ?, ?)",
        )
        .bind(conversation_id.as_str())
        .bind(digest.as_slice())
        .bind(now_ms())
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        let now = now_ms();
        let pruned_at = had_current_pointer.then_some(now);
        sqlx::query(
            "UPDATE conversations
             SET current_checkpoint_id = ?, updated_at_ms = ?,
                 history_pruned_at_ms = COALESCE(?, history_pruned_at_ms)
             WHERE conversation_id = ?",
        )
        .bind(checkpoint)
        .bind(now)
        .bind(pruned_at)
        .bind(conversation_id.as_str())
        .execute(&mut *tx)
        .await?;
        Ok(CheckpointId(checkpoint))
    }

    pub async fn history_pruned(&self, conversation_id: &ConversationId) -> Result<bool> {
        let pruned: Option<i64> = sqlx::query_scalar(
            "SELECT history_pruned_at_ms IS NOT NULL
             FROM conversations WHERE conversation_id = ?",
        )
        .bind(conversation_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        Ok(pruned.unwrap_or(0) != 0)
    }

    pub(crate) async fn require_active_head_tx(
        tx: &mut SqliteConnection,
        conversation_id: &ConversationId,
        run_id: &RunId,
        expected: CheckpointId,
    ) -> Result<()> {
        let row = sqlx::query(
            "SELECT current_checkpoint_id, active_run_id FROM conversations WHERE conversation_id = ?",
        )
        .bind(conversation_id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        match row {
            Some(row)
                if row.get::<Option<i64>, _>(0) == Some(expected.0)
                    && row.get::<Option<&str>, _>(1) == Some(run_id.as_str()) =>
            {
                Ok(())
            }
            _ => Err(Error::Store(format!(
                "run {run_id} no longer owns conversation {conversation_id} at checkpoint {expected}"
            ))),
        }
    }
}
