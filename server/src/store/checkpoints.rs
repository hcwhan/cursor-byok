//! Persists immutable internal Conversation checkpoints.
use std::collections::VecDeque;

use futures_util::TryStreamExt;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};

use crate::{
    model::{CanonicalMessage, CheckpointId, ConversationId, RunId},
    Error, Result,
};

use super::{now_ms, Store};

impl Store {
    pub async fn ensure_conversation(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<CheckpointId> {
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let checkpoint = Self::ensure_conversation_tx(&mut tx, conversation_id).await?;
        tx.commit().await?;
        session.committed();
        Ok(checkpoint)
    }

    pub async fn load_checkpoint_messages(
        &self,
        checkpoint_id: CheckpointId,
    ) -> Result<Vec<CanonicalMessage>> {
        let mut connection = self.pool.acquire().await?;
        Self::load_checkpoint_messages_tx(&mut connection, checkpoint_id.0).await
    }

    pub async fn checkpoint_parent(
        &self,
        checkpoint_id: CheckpointId,
    ) -> Result<Option<CheckpointId>> {
        let parent = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT parent_checkpoint_id FROM conversation_checkpoints WHERE checkpoint_id = ?",
        )
        .bind(checkpoint_id.0)
        .fetch_optional(&self.pool)
        .await?
        .flatten()
        .map(CheckpointId);
        Ok(parent)
    }

    pub async fn load_current_messages(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Vec<CanonicalMessage>> {
        let Some(checkpoint_id) = sqlx::query_scalar::<_, i64>(
            "SELECT current_checkpoint_id FROM conversations WHERE conversation_id = ?",
        )
        .bind(conversation_id.as_str())
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(Vec::new());
        };
        self.load_checkpoint_messages(CheckpointId(checkpoint_id))
            .await
    }

    pub async fn match_checkpoint_prefix(
        &self,
        conversation_id: &ConversationId,
        base_checkpoint_id: CheckpointId,
        additions: &[CanonicalMessage],
    ) -> Result<(CheckpointId, usize)> {
        let mut checkpoint = base_checkpoint_id;
        if additions.is_empty() {
            return Ok((checkpoint, 0));
        }
        let mut tx = self.pool.begin().await?;
        // Usually this is a new turn extending a leaf: no history scan is needed.
        let has_child: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM conversation_checkpoints WHERE conversation_id = ? AND parent_checkpoint_id = ?)"
        ).bind(conversation_id.as_str()).bind(checkpoint.0).fetch_one(&mut *tx).await?;
        if !has_child {
            return Ok((checkpoint, 0));
        }
        let mut hash = parent_hash(&mut tx, conversation_id, checkpoint).await?;
        for (index, addition) in additions.iter().enumerate() {
            hash.push(addition)?;
            // The parent fixes the complete prefix. Verify the one extra message,
            // not the entire child lineage. Imports can attach a batch in one edge.
            let child: Option<(i64, String)> = sqlx::query_as(
                "SELECT c.checkpoint_id, m.payload_json FROM conversation_checkpoints c
                 JOIN checkpoint_messages cm ON cm.checkpoint_id=c.checkpoint_id AND cm.ordinal=0
                 JOIN messages m ON m.conversation_id=cm.conversation_id AND m.message_id=cm.message_id
                 WHERE c.conversation_id=? AND c.parent_checkpoint_id=? AND c.state_digest=?
                   AND NOT EXISTS (SELECT 1 FROM checkpoint_messages other
                                   WHERE other.checkpoint_id=c.checkpoint_id AND other.ordinal!=0)"
            ).bind(conversation_id.as_str()).bind(checkpoint.0).bind(hash.digest().as_slice())
             .fetch_optional(&mut *tx).await?;
            let Some((id, payload)) = child else {
                return Ok((checkpoint, index));
            };
            if serde_json::from_str::<CanonicalMessage>(&payload)? != *addition {
                return Ok((checkpoint, index));
            }
            checkpoint = CheckpointId(id);
        }
        Ok((checkpoint, additions.len()))
    }

    pub async fn import_checkpoint(
        &self,
        conversation_id: &ConversationId,
        messages: &[CanonicalMessage],
    ) -> Result<CheckpointId> {
        let digest = message_digest(messages)?;
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let current = Self::ensure_conversation_tx(&mut tx, conversation_id).await?;
        if let Some(existing) = sqlx::query_scalar::<_, i64>(
            "SELECT checkpoint_id FROM conversation_checkpoints
             WHERE conversation_id = ? AND state_digest = ?",
        )
        .bind(conversation_id.as_str())
        .bind(digest.as_slice())
        .fetch_optional(&mut *tx)
        .await?
        {
            clear_history_pruned_tx(&mut tx, conversation_id, messages).await?;
            tx.commit().await?;
            session.committed();
            return Ok(CheckpointId(existing));
        }

        let current_messages = Self::load_checkpoint_messages_tx(&mut tx, current.0).await?;
        // Cursor re-encodes the history it sends back with its own root ids and
        // its own tool-round grouping, so comparing message ids would make every
        // turn look like a new branch off the root and re-insert the whole
        // history. Compare what the provider actually sees instead.
        let common = provider_prefix(&current_messages, messages)?;
        if common.stored == current_messages.len() && common.incoming == messages.len() {
            clear_history_pruned_tx(&mut tx, conversation_id, messages).await?;
            tx.commit().await?;
            session.committed();
            return Ok(current);
        }
        let (parent, additions) = if common.stored == current_messages.len() {
            (current, &messages[common.incoming..])
        } else {
            let root: i64 = sqlx::query_scalar(
                "SELECT checkpoint_id FROM conversation_checkpoints
                 WHERE conversation_id = ? AND parent_checkpoint_id IS NULL",
            )
            .bind(conversation_id.as_str())
            .fetch_one(&mut *tx)
            .await?;
            (CheckpointId(root), messages)
        };
        let checkpoint =
            Self::insert_checkpoint_tx(&mut tx, conversation_id, parent, additions, digest).await?;
        clear_history_pruned_tx(&mut tx, conversation_id, messages).await?;
        tx.commit().await?;
        session.committed();
        Ok(checkpoint)
    }

    pub async fn append_checkpoint(
        &self,
        conversation_id: &ConversationId,
        run_id: &RunId,
        expected: CheckpointId,
        additions: &[CanonicalMessage],
    ) -> Result<CheckpointId> {
        if additions.is_empty() {
            return Ok(expected);
        }
        let state = {
            let mut reader = self.pool.acquire().await?;
            append_hash(&mut reader, conversation_id, expected, additions).await?
        };
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let checkpoint =
            Self::append_hashed_tx(&mut tx, conversation_id, run_id, expected, additions, state)
                .await?;
        tx.commit().await?;
        session.committed();
        Ok(checkpoint)
    }

    pub async fn replace_checkpoint(
        &self,
        conversation_id: &ConversationId,
        run_id: &RunId,
        expected: CheckpointId,
        messages: &[CanonicalMessage],
    ) -> Result<CheckpointId> {
        let digest = message_digest(messages)?;
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        Self::require_active_head_tx(&mut tx, conversation_id, run_id, expected).await?;
        let root: i64 = sqlx::query_scalar(
            "SELECT checkpoint_id FROM conversation_checkpoints
             WHERE conversation_id = ? AND parent_checkpoint_id IS NULL",
        )
        .bind(conversation_id.as_str())
        .fetch_one(&mut *tx)
        .await?;
        let checkpoint = Self::insert_checkpoint_tx(
            &mut tx,
            conversation_id,
            CheckpointId(root),
            messages,
            digest,
        )
        .await?;
        let updated = sqlx::query(
            "UPDATE conversations SET current_checkpoint_id = ?, updated_at_ms = ?
             WHERE conversation_id = ? AND current_checkpoint_id = ? AND active_run_id = ?",
        )
        .bind(checkpoint.0)
        .bind(now_ms())
        .bind(conversation_id.as_str())
        .bind(expected.0)
        .bind(run_id.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated != 1 {
            return Err(Error::Store(format!(
                "lost active ownership while replacing checkpoint for run {run_id}"
            )));
        }
        sqlx::query("UPDATE runs SET head_checkpoint_id = ?, updated_at_ms = ? WHERE run_id = ?")
            .bind(checkpoint.0)
            .bind(now_ms())
            .bind(run_id.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        session.committed();
        Ok(checkpoint)
    }

    pub async fn append_message_once(
        &self,
        conversation_id: &ConversationId,
        run_id: &RunId,
        expected: CheckpointId,
        message: &CanonicalMessage,
    ) -> Result<(CheckpointId, bool)> {
        // Probe identity first: a new event need not deserialize its entire ancestry.
        // A matching id on a different fork is not a replay on this checkpoint.
        let payload: Option<String> = sqlx::query_scalar(
            "WITH RECURSIVE lineage(id) AS (
                 SELECT ?4 UNION ALL SELECT c.parent_checkpoint_id
                 FROM lineage JOIN conversation_checkpoints c ON c.checkpoint_id = lineage.id
                 WHERE c.parent_checkpoint_id IS NOT NULL
             )
             SELECT m.payload_json FROM messages m
             WHERE m.conversation_id = ?1 AND m.message_id IN (
                 SELECT ?2 UNION ALL SELECT message_id FROM messages
                 WHERE conversation_id = ?1 AND runtime_event_id = ?3
             ) AND EXISTS (
                 SELECT 1 FROM lineage CROSS JOIN checkpoint_messages cm
                 ON cm.checkpoint_id = lineage.id AND cm.message_id = m.message_id
                 WHERE cm.conversation_id = ?1
             ) LIMIT 1",
        )
        .bind(conversation_id.as_str())
        .bind(&message.message_id)
        .bind(&message.runtime_event_id)
        .bind(expected.0)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(payload) = payload {
            return if serde_json::from_str::<CanonicalMessage>(&payload)? == *message {
                Ok((expected, false))
            } else {
                Err(Error::Store(format!(
                    "message id or runtime event reused with different content: {}",
                    message.message_id
                )))
            };
        }
        let head = self
            .append_checkpoint(
                conversation_id,
                run_id,
                expected,
                std::slice::from_ref(message),
            )
            .await?;
        Ok((head, true))
    }

    pub(crate) async fn append_checkpoint_tx(
        tx: &mut SqliteConnection,
        conversation_id: &ConversationId,
        run_id: &RunId,
        expected: CheckpointId,
        additions: &[CanonicalMessage],
    ) -> Result<CheckpointId> {
        let state = append_hash(tx, conversation_id, expected, additions).await?;
        Self::append_hashed_tx(tx, conversation_id, run_id, expected, additions, state).await
    }

    async fn append_hashed_tx(
        tx: &mut SqliteConnection,
        conversation_id: &ConversationId,
        run_id: &RunId,
        expected: CheckpointId,
        additions: &[CanonicalMessage],
        state: Sha256,
    ) -> Result<CheckpointId> {
        let digest: [u8; 32] = state.clone().finalize().into();
        Self::require_active_head_tx(tx, conversation_id, run_id, expected).await?;
        if sqlx::query_scalar::<_, i64>(
            "SELECT checkpoint_id FROM conversation_checkpoints
             WHERE conversation_id = ? AND state_digest = ?",
        )
        .bind(conversation_id.as_str())
        .bind(digest.as_slice())
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
        {
            return Err(Error::Store(
                "active append would reuse an existing checkpoint instead of creating a child"
                    .into(),
            ));
        }
        let checkpoint =
            Self::insert_checkpoint_tx(tx, conversation_id, expected, additions, digest).await?;
        let updated = sqlx::query(
            "UPDATE conversations SET current_checkpoint_id = ?, updated_at_ms = ?
             WHERE conversation_id = ? AND current_checkpoint_id = ? AND active_run_id = ?",
        )
        .bind(checkpoint.0)
        .bind(now_ms())
        .bind(conversation_id.as_str())
        .bind(expected.0)
        .bind(run_id.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated != 1 {
            return Err(Error::Store(format!(
                "lost active ownership while appending checkpoint for run {run_id}"
            )));
        }
        sqlx::query("UPDATE runs SET head_checkpoint_id = ?, updated_at_ms = ? WHERE run_id = ?")
            .bind(checkpoint.0)
            .bind(now_ms())
            .bind(run_id.as_str())
            .execute(&mut *tx)
            .await?;
        let mut states = RECENT_APPEND_STATES.lock();
        if states.len() == 64 {
            states.pop_front();
        }
        states.push_back((digest, state));
        Ok(checkpoint)
    }

    async fn insert_checkpoint_tx(
        tx: &mut SqliteConnection,
        conversation_id: &ConversationId,
        parent: CheckpointId,
        additions: &[CanonicalMessage],
        digest: [u8; 32],
    ) -> Result<CheckpointId> {
        for message in additions {
            Self::put_message_tx(tx, conversation_id, message).await?;
        }
        let checkpoint = sqlx::query(
            "INSERT INTO conversation_checkpoints
             (conversation_id, parent_checkpoint_id, state_digest, created_at_ms)
             VALUES (?, ?, ?, ?)",
        )
        .bind(conversation_id.as_str())
        .bind(parent.0)
        .bind(digest.as_slice())
        .bind(now_ms())
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        for (ordinal, message) in additions.iter().enumerate() {
            sqlx::query(
                "INSERT INTO checkpoint_messages(checkpoint_id, ordinal, conversation_id, message_id)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(checkpoint)
            .bind(ordinal as i64)
            .bind(conversation_id.as_str())
            .bind(&message.message_id)
            .execute(&mut *tx)
            .await?;
        }
        Ok(CheckpointId(checkpoint))
    }
}

// The cache is content-addressed, bounded, and holds only SHA states. A speculative
// state from an outer transaction that rolled back is harmless: reads below require
// both the digest and evidence that it belongs to a materialized append/replacement.
static RECENT_APPEND_STATES: Mutex<VecDeque<([u8; 32], Sha256)>> = Mutex::new(VecDeque::new());

async fn append_hash(
    conn: &mut SqliteConnection,
    conversation: &ConversationId,
    parent: CheckpointId,
    additions: &[CanonicalMessage],
) -> Result<Sha256> {
    let mut hash = parent_hash(conn, conversation, parent).await?;
    hash.extend(additions)?;
    Ok(hash.state)
}

async fn parent_hash(
    conn: &mut SqliteConnection,
    conversation: &ConversationId,
    checkpoint: CheckpointId,
) -> Result<MessageHasher> {
    // At claim time the base can be an import whose digest describes Cursor's ids,
    // not the retained provider-equivalent ancestry. Only a head advanced by this
    // run has a digest computed over the actual stored messages.
    let key: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT c.state_digest FROM conversations v
         JOIN runs r ON r.run_id = v.active_run_id AND r.conversation_id = v.conversation_id
         JOIN conversation_checkpoints c ON c.checkpoint_id = r.head_checkpoint_id
         WHERE v.conversation_id = ? AND c.checkpoint_id = ?
           AND v.current_checkpoint_id = c.checkpoint_id AND r.base_checkpoint_id != r.head_checkpoint_id"
    ).bind(conversation.as_str()).bind(checkpoint.0).fetch_optional(&mut *conn).await?;
    if let Some(key) = key {
        if let Some((_, state)) = RECENT_APPEND_STATES
            .lock()
            .iter()
            .rev()
            .find(|(id, _)| id.as_slice() == key)
        {
            return Ok(MessageHasher {
                state: state.clone(),
                scratch: Vec::new(),
            });
        }
    }
    let mut hash = MessageHasher::default();
    let mut rows = sqlx::query(super::CHECKPOINT_MESSAGES_SQL)
        .bind(checkpoint.0)
        .fetch(conn);
    while let Some(row) = rows.try_next().await? {
        hash.push(&serde_json::from_str(row.try_get::<&str, _>(0)?)?)?;
    }
    Ok(hash)
}

#[derive(Default)]
struct MessageHasher {
    state: Sha256,
    scratch: Vec<u8>,
}

impl MessageHasher {
    fn push(&mut self, message: &CanonicalMessage) -> Result<()> {
        self.scratch.clear();
        serde_json::to_writer(&mut self.scratch, message)?;
        self.state.update((self.scratch.len() as u64).to_be_bytes());
        self.state.update(&self.scratch);
        Ok(())
    }

    fn extend<'a>(
        &mut self,
        messages: impl IntoIterator<Item = &'a CanonicalMessage>,
    ) -> Result<()> {
        for message in messages {
            self.push(message)?;
        }
        Ok(())
    }

    fn digest(&self) -> [u8; 32] {
        self.state.clone().finalize().into()
    }
}

pub(crate) fn message_digest<'a>(
    messages: impl IntoIterator<Item = &'a CanonicalMessage>,
) -> Result<[u8; 32]> {
    let mut hash = MessageHasher::default();
    hash.extend(messages)?;
    Ok(hash.digest())
}

/// Where the provider-visible prefix shared by two histories ends, as a
/// canonical index into each of them.
#[derive(Debug, PartialEq)]
struct PrefixCut {
    stored: usize,
    incoming: usize,
}

/// Finds the longest prefix whose provider projection is the same in `stored`
/// and `incoming`.
///
/// Projection groups assistant tool calls with their results, so a message
/// cannot be compared in isolation: the cut has to land on a projection
/// boundary. The two sides can hold one tool round in a different number of
/// canonical messages, so the cut is reported for each side separately.
fn provider_prefix(
    stored: &[CanonicalMessage],
    incoming: &[CanonicalMessage],
) -> Result<PrefixCut> {
    let stored_projection = crate::model::project_messages_with_ends(stored)?;
    let incoming_projection = crate::model::project_messages_with_ends(incoming)?;
    let mut cut = PrefixCut {
        stored: 0,
        incoming: 0,
    };
    for ((left, stored_end), (right, incoming_end)) in
        stored_projection.iter().zip(incoming_projection.iter())
    {
        // `ProjectedMessage` carries the internal message id, which Cursor
        // re-encodes on every turn; only the provider-visible body decides
        // whether the histories agree.
        if left.role != right.role || left.content != right.content {
            break;
        }
        cut = PrefixCut {
            stored: *stored_end,
            incoming: *incoming_end,
        };
    }
    Ok(cut)
}

async fn clear_history_pruned_tx(
    tx: &mut SqliteConnection,
    conversation_id: &ConversationId,
    messages: &[CanonicalMessage],
) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE conversations SET history_pruned_at_ms = NULL
         WHERE conversation_id = ? AND history_pruned_at_ms IS NOT NULL",
    )
    .bind(conversation_id.as_str())
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::model::{
        CanonicalMessage, MessageContent, Origin, Role, ToolCallContent, ToolResultContent,
        ToolRoundId,
    };

    use super::*;

    fn user(id: &str, text: &str) -> CanonicalMessage {
        CanonicalMessage::text(id, Role::User, Origin::User, text)
    }

    fn assistant(id: &str, round: Option<&str>, call_id: Option<&str>) -> CanonicalMessage {
        CanonicalMessage {
            message_id: id.into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: "answer".into(),
                thinking: String::new(),
                tool_round_id: round.map(ToolRoundId::new),
                replay_state: None,
                tool_calls: call_id
                    .map(|call_id| {
                        vec![ToolCallContent {
                            index: 0,
                            call_id: call_id.into(),
                            name: "Read".into(),
                            arguments: serde_json::json!({"path": "/a"}),
                        }]
                    })
                    .unwrap_or_default(),
            },
            runtime_event_id: None,
        }
    }

    fn tool_result(id: &str, call_id: &str) -> CanonicalMessage {
        CanonicalMessage {
            message_id: id.into(),
            role: Role::Tool,
            origin: Origin::Tool,
            content: MessageContent::ToolResult(ToolResultContent {
                call_id: call_id.into(),
                name: "Read".into(),
                content: "ok".into(),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
            runtime_event_id: None,
        }
    }

    async fn set_current(store: &Store, conversation: &ConversationId, checkpoint: CheckpointId) {
        sqlx::query("UPDATE conversations SET current_checkpoint_id = ? WHERE conversation_id = ?")
            .bind(checkpoint.0)
            .bind(conversation.as_str())
            .execute(store.pool())
            .await
            .unwrap();
    }

    async fn checkpoint_rows(store: &Store, conversation: &ConversationId) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM conversation_checkpoints WHERE conversation_id = ?",
        )
        .bind(conversation.as_str())
        .fetch_one(store.pool())
        .await
        .unwrap()
    }

    async fn claim(store: &Store, conversation: &ConversationId, run: &RunId, base: CheckpointId) {
        use crate::model::{ModelSpec, PreparedRun, PromptSpec, RunAction, RunKind};
        store
            .claim_run(&PreparedRun {
                run_id: run.clone(),
                cursor_request_id: None,
                conversation_id: conversation.clone(),
                kind: RunKind::Root,
                model: ModelSpec::new("fixture"),
                prompt: PromptSpec {
                    instructions: String::new(),
                    tools: vec![],
                },
                initial_messages: vec![],
                action: RunAction::Start,
                base_checkpoint_id: base,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn runtime_event_reuse_is_idempotent_only_on_its_own_lineage() {
        let (_dir, store) = crate::store::testing::temp_store().await;
        let c = ConversationId::new("replay");
        let r = RunId::new("r");
        let mut message = user("stable-id", "intent");
        message.runtime_event_id = Some("event".into());
        store
            .import_checkpoint(&c, std::slice::from_ref(&message))
            .await
            .unwrap();
        let fork = store
            .import_checkpoint(&c, &[user("other", "another branch")])
            .await
            .unwrap();
        claim(&store, &c, &r, fork).await;
        let (head, inserted) = store
            .append_message_once(&c, &r, fork, &message)
            .await
            .unwrap();
        assert!(inserted);
        assert_eq!(
            store
                .append_message_once(&c, &r, head, &message)
                .await
                .unwrap(),
            (head, false)
        );
        let mut changed = message.clone();
        changed.message_id = "new-id-same-event".into();
        assert!(store
            .append_message_once(&c, &r, head, &changed)
            .await
            .is_err());
        changed.message_id = message.message_id.clone();
        changed.runtime_event_id = None;
        assert!(store
            .append_message_once(&c, &r, head, &changed)
            .await
            .is_err());
        assert_eq!(
            store.load_checkpoint_messages(head).await.unwrap(),
            [user("other", "another branch"), message]
        );
    }

    #[tokio::test]
    async fn imported_ids_never_seed_the_hash_of_a_materialized_append() {
        let (_dir, store) = crate::store::testing::temp_store().await;
        let original = ConversationId::new("cached");
        let imported = ConversationId::new("reencoded");
        let wire = [user("remote", "seed"), user("follow", "next")];
        let root = store.ensure_conversation(&original).await.unwrap();
        let run = RunId::new("populate");
        claim(&store, &original, &run, root).await;
        store
            .append_checkpoint(&original, &run, root, &wire)
            .await
            .unwrap();

        let seed = store
            .import_checkpoint(&imported, &[user("local", "seed")])
            .await
            .unwrap();
        set_current(&store, &imported, seed).await;
        let base = store.import_checkpoint(&imported, &wire).await.unwrap();
        let run = RunId::new("consume");
        claim(&store, &imported, &run, base).await;
        let child = store
            .append_checkpoint(&imported, &run, base, &[user("end", "last")])
            .await
            .unwrap();
        let actual: Vec<u8> = sqlx::query_scalar(
            "SELECT state_digest FROM conversation_checkpoints WHERE checkpoint_id = ?",
        )
        .bind(child.0)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            actual,
            message_digest(&[
                user("local", "seed"),
                user("follow", "next"),
                user("end", "last")
            ])
            .unwrap()
        );
    }

    #[tokio::test]
    async fn replay_follows_only_exact_single_message_edges_after_reopening() {
        let (dir, store) = crate::store::testing::temp_store().await;
        let conversation = ConversationId::new("forks");
        let a = user("a", "seed");
        let b = user("b", "first");
        let c = user("c", "second");
        let base = store
            .import_checkpoint(&conversation, std::slice::from_ref(&a))
            .await
            .unwrap();
        set_current(&store, &conversation, base).await;
        let one = store
            .import_checkpoint(&conversation, &[a.clone(), b.clone()])
            .await
            .unwrap();
        let _batch = store
            .import_checkpoint(&conversation, &[a.clone(), c.clone(), b.clone()])
            .await
            .unwrap();
        set_current(&store, &conversation, one).await;
        let two = store
            .import_checkpoint(&conversation, &[a, b.clone(), c.clone()])
            .await
            .unwrap();
        drop(store);
        let reopened = Store::connect(&format!(
            "sqlite://{}",
            dir.path().join("test.db").display()
        ))
        .await
        .unwrap();
        assert_eq!(
            reopened
                .match_checkpoint_prefix(&conversation, base, &[b.clone(), c.clone()])
                .await
                .unwrap(),
            (two, 2)
        );
        assert_eq!(
            reopened
                .match_checkpoint_prefix(&conversation, base, &[c, b])
                .await
                .unwrap(),
            (base, 0)
        );
        assert_eq!(
            reopened
                .match_checkpoint_prefix(&conversation, base, &[user("b", "changed")])
                .await
                .unwrap(),
            (base, 0)
        );
    }

    #[tokio::test]
    async fn tool_appends_hash_the_materialized_parent_even_when_ids_repeat_in_another_store() {
        use crate::model::{ToolCall, ToolResult, ToolRoundAssistant};
        let (_dir_a, a) = crate::store::testing::temp_store().await;
        let (_dir_b, b) = crate::store::testing::temp_store().await;
        let conversation = ConversationId::new("same");
        let run = RunId::new("same-run");
        let mut heads = Vec::new();
        for (store, text) in [(&a, "alpha"), (&b, "beta")] {
            let seed = store
                .import_checkpoint(&conversation, &[user("old", text)])
                .await
                .unwrap();
            set_current(store, &conversation, seed).await;
            let head = store
                .import_checkpoint(
                    &conversation,
                    &[user("reencoded", text), user("new", "new")],
                )
                .await
                .unwrap();
            claim(store, &conversation, &run, head).await;
            heads.push(head);
        }
        for n in 0..3 {
            let id = format!("call-{n}");
            let round = ToolRoundId::new(format!("round-{n}"));
            for (i, store) in [&a, &b].into_iter().enumerate() {
                store
                    .create_tool_round(
                        &round,
                        &run,
                        heads[i],
                        &ToolRoundAssistant {
                            text: String::new(),
                            thinking: String::new(),
                            model_call_id: id.clone(),
                            replay_state: None,
                        },
                        &[ToolCall {
                            index: 0,
                            call_id: id.clone(),
                            model_call_id: id.clone(),
                            name: "Read".into(),
                            arguments_text: "{}".into(),
                            arguments: serde_json::json!({}),
                            argument_error: None,
                        }],
                        None,
                    )
                    .await
                    .unwrap();
                let result = ToolResult {
                    call_id: id.clone(),
                    content: "ok".into(),
                    is_error: false,
                    parts: vec![],
                    image: None,
                };
                if i == 1 && n == 1 {
                    sqlx::query("CREATE TRIGGER reject_receipt BEFORE UPDATE OF committed_checkpoint_id ON tool_round_calls BEGIN SELECT RAISE(ABORT,'receipt failed'); END")
                        .execute(store.pool()).await.unwrap();
                    assert!(store
                        .commit_tool_result(&conversation, &run, &round, &result)
                        .await
                        .is_err());
                    assert_eq!(
                        store
                            .conversation(&conversation)
                            .await
                            .unwrap()
                            .unwrap()
                            .current_checkpoint_id,
                        heads[i]
                    );
                    sqlx::query("DROP TRIGGER reject_receipt")
                        .execute(store.pool())
                        .await
                        .unwrap();
                }
                let committed = store
                    .commit_tool_result(&conversation, &run, &round, &result)
                    .await
                    .unwrap();
                heads[i] = committed.checkpoint_id;
                let persisted: Vec<u8> = sqlx::query_scalar(
                    "SELECT state_digest FROM conversation_checkpoints WHERE checkpoint_id=?",
                )
                .bind(heads[i].0)
                .fetch_one(store.pool())
                .await
                .unwrap();
                let history = store.load_checkpoint_messages(heads[i]).await.unwrap();
                assert_eq!(history[0].message_id, "old");
                assert_eq!(persisted, message_digest(&history).unwrap());
            }
        }
    }

    #[tokio::test]
    async fn a_reencoded_history_appends_only_the_new_messages() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        let conversation = ConversationId::new("conversation");
        store.ensure_conversation(&conversation).await.unwrap();
        let first = store
            .import_checkpoint(
                &conversation,
                &[user("cursor-root:0", "one"), assistant("a1", None, None)],
            )
            .await
            .unwrap();
        set_current(&store, &conversation, first).await;
        let before = checkpoint_rows(&store, &conversation).await;

        // Cursor sends the same conversation back with its own ids.
        let second = store
            .import_checkpoint(
                &conversation,
                &[
                    user("cursor-root:0", "one"),
                    assistant("cursor-root:1", None, None),
                    user("cursor-root:2", "two"),
                ],
            )
            .await
            .unwrap();
        assert_ne!(second, first);
        let rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT checkpoint_id, parent_checkpoint_id FROM conversation_checkpoints
             WHERE conversation_id = ? ORDER BY checkpoint_id",
        )
        .bind(conversation.as_str())
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(rows.len() as i64, before + 1, "one new checkpoint only");
        let (_, parent) = *rows.last().unwrap();
        assert_eq!(
            parent, first.0,
            "the new checkpoint extends the current head"
        );
        let added: Vec<String> = sqlx::query_scalar(
            "SELECT message_id FROM checkpoint_messages WHERE checkpoint_id = ?
             ORDER BY ordinal",
        )
        .bind(second.0)
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(added, ["cursor-root:2"]);
    }

    #[tokio::test]
    async fn a_tool_round_is_compared_as_one_provider_group() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        let conversation = ConversationId::new("conversation");
        store.ensure_conversation(&conversation).await.unwrap();
        let first = store
            .import_checkpoint(
                &conversation,
                &[
                    user("cursor-root:0", "one"),
                    assistant("assistant-1", Some("round-1"), Some("call-1")),
                    tool_result("result-1", "call-1"),
                ],
            )
            .await
            .unwrap();
        set_current(&store, &conversation, first).await;

        // The same round arrives regrouped under Cursor's own ids.
        let second = store
            .import_checkpoint(
                &conversation,
                &[
                    user("cursor-root:0", "one"),
                    assistant("cursor-root:1", Some("cursor-round"), Some("call-1")),
                    tool_result("cursor-root:2", "call-1"),
                    user("cursor-root:3", "two"),
                ],
            )
            .await
            .unwrap();
        let added: Vec<String> = sqlx::query_scalar(
            "SELECT message_id FROM checkpoint_messages WHERE checkpoint_id = ?
             ORDER BY ordinal",
        )
        .bind(second.0)
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(added, ["cursor-root:3"]);
    }

    fn round_call(id: &str, calls: &[(usize, &str)]) -> CanonicalMessage {
        let mut message = assistant(id, Some("round"), None);
        let MessageContent::Assistant {
            text, tool_calls, ..
        } = &mut message.content
        else {
            unreachable!()
        };
        text.clear();
        *tool_calls = calls
            .iter()
            .map(|(index, call_id)| ToolCallContent {
                index: *index,
                call_id: (*call_id).into(),
                name: "Read".into(),
                arguments: serde_json::json!({"path": "/a"}),
            })
            .collect();
        message
    }

    /// The stored history can hold one tool round as several assistant
    /// messages while Cursor sends it back as one. The cut into the incoming
    /// history must be counted in the incoming messages, not the stored ones;
    /// using the stored count sliced past the end and panicked the Run.
    #[tokio::test]
    async fn a_round_stored_in_more_messages_than_cursor_sends_appends_only_the_new_ones() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        let conversation = ConversationId::new("conversation");
        store.ensure_conversation(&conversation).await.unwrap();
        let first = store
            .import_checkpoint(
                &conversation,
                &[
                    user("cursor-root:0", "one"),
                    round_call("assistant-1", &[(0, "call-1")]),
                    tool_result("result-1", "call-1"),
                    round_call("assistant-2", &[(1, "call-2")]),
                    tool_result("result-2", "call-2"),
                ],
            )
            .await
            .unwrap();
        set_current(&store, &conversation, first).await;

        let second = store
            .import_checkpoint(
                &conversation,
                &[
                    user("cursor-root:0", "one"),
                    round_call("cursor-root:1", &[(0, "call-1"), (1, "call-2")]),
                    tool_result("cursor-root:2", "call-1"),
                    tool_result("cursor-root:3", "call-2"),
                    user("cursor-root:4", "two"),
                ],
            )
            .await
            .expect("an equivalent regrouped round imports");
        let added: Vec<String> = sqlx::query_scalar(
            "SELECT message_id FROM checkpoint_messages WHERE checkpoint_id = ?
             ORDER BY ordinal",
        )
        .bind(second.0)
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(added, ["cursor-root:4"], "only the new turn is appended");

        let unchanged = store
            .import_checkpoint(
                &conversation,
                &[
                    user("cursor-root:0", "one"),
                    round_call("cursor-root:1", &[(0, "call-1"), (1, "call-2")]),
                    tool_result("cursor-root:2", "call-1"),
                    tool_result("cursor-root:3", "call-2"),
                ],
            )
            .await
            .expect("an equivalent history with nothing new imports");
        assert_eq!(unchanged, first, "nothing new keeps the current checkpoint");
    }
}
