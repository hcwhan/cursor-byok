//! Prunes dead checkpoint lineages and reclaims SQLite space at startup.

use sqlx::{Sqlite, Transaction};

use crate::Result;

use super::{now_ms, RetentionSettings, Store};

/// How often the resident desktop process repeats the prune. Startup alone
/// leaves a tray-resident app growing for weeks; hourly is cheap because the
/// prune is a few indexed deletes when nothing is dead.
const PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Prune lineages that have been detached for at least this long, so a run in
/// flight when the process last exited keeps its recovery window.
pub(crate) const PRUNE_GRACE_MS: i64 = 24 * 60 * 60 * 1000;

/// Wire blobs younger than this are kept even when unreferenced: the client
/// KV store holds them anyway, but deleting recent ones trades a round trip
/// back to the client for no meaningful space.
pub(crate) const BLOB_GRACE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Estimated dead-lineage bytes that justify a VACUUM, which rewrites and
/// fsyncs the whole database file.
pub(crate) const VACUUM_THRESHOLD_BYTES: i64 = 32 * 1024 * 1024;

impl Store {
    /// Runs the prune once now and then hourly for the life of the process.
    pub(crate) fn spawn_periodic_prune(&self) {
        let store = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PRUNE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick fires immediately; startup already pruned.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(error) = store.prune_dead_lineages().await {
                    tracing::warn!(%error, "periodic lineage prune skipped");
                }
                match store.retention_settings().await {
                    Ok(settings) => {
                        if let Err(error) = store.prune_expired_calls(settings, now_ms()).await {
                            tracing::warn!(%error, "retention prune skipped");
                        }
                    }
                    Err(error) => tracing::warn!(%error, "retention settings unreadable"),
                }
            }
        });
    }

    /// Removes checkpoints, messages, tool rounds, and wire blobs that no
    /// live lineage references, then rewrites the file when that is expected
    /// to free meaningful space.
    pub(crate) async fn prune_dead_lineages(&self) -> Result<()> {
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let pruned = prune_tx(&mut tx).await?;
        tx.commit().await?;
        session.committed();
        // VACUUM takes its own write session; retaining this guard would deadlock.
        drop(session);
        if pruned.checkpoints == 0 && pruned.messages == 0 {
            return Ok(());
        }
        tracing::info!(
            checkpoints = pruned.checkpoints,
            messages = pruned.messages,
            tool_rounds = pruned.tool_rounds,
            blobs = pruned.blobs,
            estimated_reclaim_bytes = pruned.estimated_bytes,
            "pruned dead checkpoint lineages"
        );
        if pruned.estimated_bytes >= VACUUM_THRESHOLD_BYTES {
            self.compact_checked(true).await?;
        }
        Ok(())
    }

    /// VACUUM cannot run inside a transaction. The write session holds every
    /// other writer out while it rewrites the file.
    pub async fn vacuum(&self) -> Result<()> {
        self.compact().await?;
        Ok(())
    }

    /// VACUUM and report the file size on both sides, so the console can show
    /// what the user's button actually reclaimed.
    pub async fn compact(&self) -> Result<Compaction> {
        self.compact_checked(false).await
    }

    async fn compact_checked(&self, automatic: bool) -> Result<Compaction> {
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let (bytes_before, file): (i64, String) = sqlx::query_as(
            "SELECT page_count*page_size, file FROM pragma_page_count(), pragma_page_size(), pragma_database_list() WHERE name='main'"
        ).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        let unchanged = Compaction {
            bytes_before,
            bytes_after: bytes_before,
        };
        if file.is_empty() {
            session.committed();
            return Ok(unchanged);
        }
        let budget = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let path = std::path::Path::new(&file).canonicalize()?;
            let bytes = path.metadata()?.len().max(bytes_before as u64);
            vacuum_budget(bytes, u64::MAX, automatic)?;
            let dir = path
                .parent()
                .ok_or_else(|| std::io::Error::other("database has no directory"))?;
            vacuum_budget(bytes, available_disk_bytes(dir)?, automatic)
        })
        .await
        .map_err(|err| crate::Error::Store(format!("VACUUM preflight task: {err}")))?;
        if let Err(err) = budget {
            session.committed();
            if automatic {
                tracing::info!(%err, "skipping automatic VACUUM");
                return Ok(unchanged);
            }
            return Err(crate::Error::Store(format!("VACUUM preflight: {err}")));
        }
        session.execute_direct("VACUUM").await?;
        let mut tx = session.begin().await?;
        let bytes_after = sqlx::query_scalar(
            "SELECT page_count*page_size FROM pragma_page_count(), pragma_page_size()",
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        session.committed();
        tracing::info!(bytes_before, bytes_after, "database compacted");
        Ok(Compaction {
            bytes_before,
            bytes_after,
        })
    }

    /// Deletes call records older than the retention cutoff, with their
    /// request/response details and trace artifacts. Conversations, messages
    /// and wire blobs are not call records and stay. Returns the calls removed.
    pub async fn prune_expired_calls(&self, settings: RetentionSettings, now: i64) -> Result<u64> {
        let Some(cutoff) = settings.cutoff_ms(now) else {
            return Ok(0);
        };
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        sqlx::query("DELETE FROM llm_call_requests WHERE call_id IN (SELECT call_id FROM llm_calls WHERE created_at_ms < ?)")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM llm_call_response_chunks WHERE call_id IN (SELECT call_id FROM llm_calls WHERE created_at_ms < ?)")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?;
        let removed = sqlx::query("DELETE FROM llm_calls WHERE created_at_ms < ?")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        session.committed();
        drop(session);
        if removed > 0 {
            tracing::info!(
                removed,
                cutoff,
                "pruned model calls past the retention period"
            );
            // Same rule as the lineage prune: only rewrite the whole file when
            // the freed space is worth the fsync.
            let freed = removed * 1024;
            if freed >= VACUUM_THRESHOLD_BYTES as u64 {
                self.compact_checked(true).await?;
            }
        }
        Ok(removed)
    }
}

fn vacuum_budget(bytes: u64, free: u64, automatic: bool) -> std::io::Result<()> {
    if automatic && bytes > 512 * 1024 * 1024 {
        return Err(std::io::Error::other(format!(
            "database is {bytes} bytes, above automatic 512 MiB limit"
        )));
    }
    let required = bytes.saturating_mul(2).saturating_add(32 * 1024 * 1024);
    if free < required {
        return Err(std::io::Error::other(format!(
            "{required} bytes required, {free} available"
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn available_disk_bytes(dir: &std::path::Path) -> std::io::Result<u64> {
    let output = std::process::Command::new("/bin/df")
        .env("LC_ALL", "C")
        .current_dir(dir)
        .args(["-Pk", "."])
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other("df failed"));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let columns: Vec<_> = text
        .lines()
        .nth(1)
        .unwrap_or_default()
        .split_ascii_whitespace()
        .collect();
    let mut candidates = columns.windows(4).filter_map(|v| {
        v[0].parse::<u64>().ok()?;
        v[1].parse::<u64>().ok()?;
        v[3].strip_suffix('%')?.parse::<u32>().ok()?;
        v[2].parse::<i64>().ok()
    });
    match (candidates.next(), candidates.next()) {
        (Some(kib), None) => Ok((kib.max(0) as u64).saturating_mul(1024)),
        _ => Err(std::io::Error::other(
            "df returned ambiguous available space",
        )),
    }
}

#[cfg(windows)]
fn available_disk_bytes(dir: &std::path::Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            path: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let mut path: Vec<u16> = dir.as_os_str().encode_wide().collect();
    if !path.ends_with(&[92]) {
        path.push(92);
    }
    path.push(0);
    let mut available = 0;
    // SAFETY: path is NUL terminated and available points to writable storage.
    if unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(available)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Compaction {
    pub bytes_before: i64,
    pub bytes_after: i64,
}

#[derive(Debug, Default, PartialEq)]
struct PruneResult {
    checkpoints: i64,
    messages: i64,
    tool_rounds: i64,
    blobs: i64,
    estimated_bytes: i64,
}

/// One canonical definition of checkpoint liveness: every ancestor of a
/// conversation head, where a head only counts while its conversation has an
/// active run or was updated inside the grace window. Everything else is a
/// dead branch left behind by compaction replacement or an abandoned resume.
async fn fill_live_checkpoints(tx: &mut Transaction<'_, Sqlite>) -> Result<()> {
    sqlx::query(
        "CREATE TEMP TABLE IF NOT EXISTS live_checkpoints(checkpoint_id INTEGER PRIMARY KEY)",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query("DELETE FROM live_checkpoints")
        .execute(&mut **tx)
        .await?;
    // A conversation is live while a run holds it or its head checkpoint was
    // written inside the grace window. conversations.updated_at_ms refreshes
    // on every run finish, so it cannot distinguish a quiet conversation
    // from one that just compacted; the head checkpoint's own creation time
    // is the lineage's last real write.
    sqlx::query(
        "WITH RECURSIVE lineage(checkpoint_id) AS (
             SELECT current_checkpoint_id FROM conversations c
             JOIN conversation_checkpoints h ON h.checkpoint_id = c.current_checkpoint_id
             WHERE c.current_checkpoint_id IS NOT NULL
               AND (c.active_run_id IS NOT NULL OR h.created_at_ms >= ?)
             UNION
             SELECT ck.parent_checkpoint_id
             FROM lineage l
             JOIN conversation_checkpoints ck ON ck.checkpoint_id = l.checkpoint_id
             WHERE ck.parent_checkpoint_id IS NOT NULL
         )
         INSERT OR IGNORE INTO live_checkpoints
         SELECT checkpoint_id FROM lineage",
    )
    .bind(now_ms() - PRUNE_GRACE_MS)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn prune_tx(tx: &mut Transaction<'_, Sqlite>) -> Result<PruneResult> {
    fill_live_checkpoints(tx).await?;

    // Every constraint here is NO ACTION, so deletes run leaves-first:
    // tool_round_calls before tool_rounds, tool_rounds and runs before the
    // checkpoints they pin, and only after the checkpoints are gone do
    // messages lose their last referencer. Runs whose base or head sits on a
    // dead checkpoint belong to that lineage and must go too — a run still
    // marked running over a dead lineage is the crashed-run case pruning
    // exists to clear.
    sqlx::query(
        "DELETE FROM checkpoint_messages
         WHERE checkpoint_id NOT IN (SELECT checkpoint_id FROM live_checkpoints)",
    )
    .execute(&mut **tx)
    .await?;
    // Input anchors pin a base checkpoint so retries of the same input id
    // resolve to the same lineage; an anchor into a dead lineage can never be
    // retried again.
    sqlx::query(
        "DELETE FROM input_anchors
         WHERE base_checkpoint_id NOT IN (SELECT checkpoint_id FROM live_checkpoints)",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM tool_round_calls
         WHERE round_id NOT IN (
             SELECT round_id FROM tool_rounds
             WHERE base_checkpoint_id IN (SELECT checkpoint_id FROM live_checkpoints)
         )",
    )
    .execute(&mut **tx)
    .await?;
    let tool_rounds = sqlx::query(
        "DELETE FROM tool_rounds
         WHERE base_checkpoint_id NOT IN (SELECT checkpoint_id FROM live_checkpoints)",
    )
    .execute(&mut **tx)
    .await?
    .rows_affected() as i64;
    sqlx::query(
        "DELETE FROM runs
         WHERE base_checkpoint_id NOT IN (SELECT checkpoint_id FROM live_checkpoints)
            OR (head_checkpoint_id IS NOT NULL
                AND head_checkpoint_id NOT IN (SELECT checkpoint_id FROM live_checkpoints))",
    )
    .execute(&mut **tx)
    .await?;
    let checkpoints = sqlx::query(
        "DELETE FROM conversation_checkpoints
         WHERE checkpoint_id NOT IN (SELECT checkpoint_id FROM live_checkpoints)",
    )
    .execute(&mut **tx)
    .await?
    .rows_affected() as i64;
    let messages = sqlx::query(
        "DELETE FROM messages
         WHERE message_id NOT IN (SELECT message_id FROM checkpoint_messages)",
    )
    .execute(&mut **tx)
    .await?
    .rows_affected() as i64;

    // Wire blobs are a cache of what was handed to the client KV store; the
    // client still holds them and blob_sync falls back to a KV GET when one
    // is missing. Keep anything recent, plus anything a retained trace still
    // references. Edges reference blobs from both sides, so the dead set is
    // pinned first and its edges go before the blobs they point at.
    sqlx::query("CREATE TEMP TABLE IF NOT EXISTS dead_blobs(blob_id BLOB PRIMARY KEY)")
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM dead_blobs")
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT OR IGNORE INTO dead_blobs
         SELECT blob_id FROM blobs
         WHERE created_at_ms < ?
           AND blob_id NOT IN (SELECT blob_id FROM cursor_run_trace_artifacts)",
    )
    .bind(now_ms() - BLOB_GRACE_MS)
    .execute(&mut **tx)
    .await?;
    // Read tool attachments are durable message references, not wire cache.
    let read_images: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT json_extract(payload_json, '$.content.image.blob_id')
         FROM messages WHERE json_type(payload_json, '$.content.image.blob_id') = 'text'",
    )
    .fetch_all(&mut **tx)
    .await?;
    for image in read_images {
        let id = super::BlobId::from_base64(&image)?;
        sqlx::query("DELETE FROM dead_blobs WHERE blob_id = ?")
            .bind(id.as_bytes().as_slice())
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query("DELETE FROM blob_edges WHERE parent_blob_id IN (SELECT blob_id FROM dead_blobs)")
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM blob_edges WHERE child_blob_id IN (SELECT blob_id FROM dead_blobs)")
        .execute(&mut **tx)
        .await?;
    let blobs = sqlx::query("DELETE FROM blobs WHERE blob_id IN (SELECT blob_id FROM dead_blobs)")
        .execute(&mut **tx)
        .await?
        .rows_affected() as i64;

    let estimated_bytes = sqlx::query_scalar::<_, i64>(
        "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
    )
    .fetch_one(&mut **tx)
    .await
    .unwrap_or(0);

    Ok(PruneResult {
        checkpoints,
        messages,
        tool_rounds,
        blobs,
        estimated_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConversationId, RunId};
    use crate::store::RetentionPolicy;
    use crate::store::Store;
    use std::collections::HashSet;

    async fn store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let database_url = format!("sqlite://{}", directory.path().join("test.db").display());
        let store = Store::connect(&database_url).await.unwrap();
        (directory, store)
    }

    use crate::model::{ModelSpec, PreparedRun, PromptSpec, RunAction, RunKind};

    #[test]
    fn automatic_vacuum_requires_both_size_and_disk_budgets() {
        let limit = 512 * 1024 * 1024;
        let required = 2 * limit + 32 * 1024 * 1024;
        assert!(vacuum_budget(limit, required, true).is_ok());
        assert!(vacuum_budget(limit + 1, u64::MAX, true).is_err());
        assert!(vacuum_budget(limit, required - 1, true).is_err());
        assert!(vacuum_budget(limit + 1, u64::MAX, false).is_ok());
        assert!(vacuum_budget(limit, 0, false).is_err());
    }

    async fn checkpoint_line(store: &Store, conversation: &str, heads: usize) -> Vec<i64> {
        let conversation_id = ConversationId::new(conversation);
        let base = store.ensure_conversation(&conversation_id).await.unwrap();
        let run_id = RunId::new(format!("{conversation}-run"));
        store
            .claim_run(&PreparedRun {
                run_id: run_id.clone(),
                cursor_request_id: None,
                conversation_id: conversation_id.clone(),
                kind: RunKind::Root,
                model: ModelSpec::new("test-model"),
                prompt: PromptSpec {
                    instructions: String::new(),
                    tools: Vec::new(),
                },
                initial_messages: Vec::new(),
                action: RunAction::Start,
                base_checkpoint_id: base,
            })
            .await
            .unwrap();
        let mut current = base;
        let mut ids = Vec::new();
        for index in 0..heads {
            let message = crate::model::CanonicalMessage::text(
                format!("{conversation}-m{index}"),
                crate::model::Role::User,
                crate::model::Origin::User,
                "x",
            );
            current = store
                .append_checkpoint(&conversation_id, &run_id, current, &[message])
                .await
                .unwrap();
            ids.push(current.0);
        }
        store
            .finish_run(&run_id, crate::store::RunStatus::Completed, None, None)
            .await
            .unwrap();
        ids
    }

    async fn checkpoint_ids(store: &Store) -> HashSet<i64> {
        let rows: Vec<(i64,)> =
            sqlx::query_as("SELECT checkpoint_id FROM conversation_checkpoints")
                .fetch_all(store.pool())
                .await
                .unwrap();
        rows.into_iter().map(|row| row.0).collect()
    }

    #[tokio::test]
    async fn prunes_dead_lineages_and_keeps_the_live_one() {
        let (_directory, store) = store().await;
        let live = checkpoint_line(&store, "live", 3).await;
        let dead = checkpoint_line(&store, "dead", 2).await;
        let dead_head = *dead.last().expect("dead lineage has a head");
        sqlx::query(
            "UPDATE conversation_checkpoints SET created_at_ms = ? WHERE checkpoint_id = ?",
        )
        .bind(now_ms() - PRUNE_GRACE_MS - 1)
        .bind(dead_head)
        .execute(store.pool())
        .await
        .unwrap();

        store.prune_dead_lineages().await.unwrap();

        let remaining = checkpoint_ids(&store).await;
        assert!(live.iter().all(|id| remaining.contains(id)));
        assert!(dead.iter().all(|id| !remaining.contains(id)));
        let messages: Vec<(String,)> =
            sqlx::query_as("SELECT message_id FROM messages WHERE message_id LIKE 'dead-%'")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert!(messages.is_empty());
    }

    #[tokio::test]
    async fn cleanup_keeps_old_read_images_referenced_by_live_messages() {
        use crate::model::{
            CanonicalMessage, MessageContent, Origin, Role, ToolImageReference, ToolResultContent,
        };
        let (_directory, store) = store().await;
        let image = store.put_blob(b"read image", &[]).await.unwrap();
        let unused = store
            .put_blob(b"unreferenced wire data", &[])
            .await
            .unwrap();
        let conversation = ConversationId::new("with-image");
        let checkpoint = store
            .import_checkpoint(
                &conversation,
                &[CanonicalMessage {
                    message_id: "read-image".into(),
                    role: Role::Tool,
                    origin: Origin::Tool,
                    runtime_event_id: None,
                    content: MessageContent::ToolResult(ToolResultContent {
                        call_id: "read".into(),
                        name: "Read".into(),
                        content: "image".into(),
                        is_error: false,
                        image: Some(ToolImageReference {
                            blob_id: image.to_base64(),
                            mime_type: "image/png".into(),
                            path: "a.png".into(),
                        }),
                        provider_parts: Vec::new(),
                    }),
                }],
            )
            .await
            .unwrap();
        sqlx::query("UPDATE conversations SET current_checkpoint_id=? WHERE conversation_id=?")
            .bind(checkpoint.0)
            .bind(conversation.as_str())
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE blobs SET created_at_ms = ?")
            .bind(now_ms() - BLOB_GRACE_MS - 1)
            .execute(store.pool())
            .await
            .unwrap();
        store.prune_dead_lineages().await.unwrap();
        assert_eq!(
            store.get_blob(&image).await.unwrap().as_deref(),
            Some(b"read image".as_slice())
        );
        assert!(store.get_blob(&unused).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn keeps_a_recently_detached_lineage_inside_the_grace_window() {
        let (_directory, store) = store().await;
        let detached = checkpoint_line(&store, "detached", 2).await;
        // Detached but recent: the head checkpoint was written moments ago, so
        // the lineage stays for its recovery window without any manual pin.
        store.prune_dead_lineages().await.unwrap();

        let remaining = checkpoint_ids(&store).await;
        assert!(detached.iter().all(|id| remaining.contains(id)));
    }

    #[tokio::test]
    async fn startup_pruning_finishes_when_large_databases_need_vacuum() {
        let (directory, store) = store().await;
        let live = checkpoint_line(&store, "live", 2).await;
        let dead = checkpoint_line(&store, "dead", 2).await;
        sqlx::query(
            "UPDATE conversation_checkpoints SET created_at_ms = ? WHERE checkpoint_id = ?",
        )
        .bind(now_ms() - PRUNE_GRACE_MS - 1)
        .bind(dead.last().unwrap())
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO blobs(blob_id, data, created_at_ms) VALUES (?, zeroblob(?), ?)")
            .bind([0_u8; 32].as_slice())
            .bind(VACUUM_THRESHOLD_BYTES)
            .bind(now_ms() - BLOB_GRACE_MS - 1)
            .execute(store.pool())
            .await
            .unwrap();

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.prune_dead_lineages(),
        )
        .await
        .expect("startup pruning must finish when vacuuming a large database")
        .unwrap();

        let remaining = checkpoint_ids(&store).await;
        assert!(live.iter().all(|id| remaining.contains(id)));
        assert!(dead.iter().all(|id| !remaining.contains(id)));
        let database_bytes: i64 = sqlx::query_scalar(
            "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(database_bytes < VACUUM_THRESHOLD_BYTES);
        checkpoint_line(&store, "after-vacuum", 1).await;

        store.pool().close().await;
        let reopened = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        reopened.prune_dead_lineages().await.unwrap();
        assert_eq!(checkpoint_ids(&reopened).await.len(), remaining.len() + 2);
    }

    #[tokio::test]
    async fn vacuum_rewrites_the_file_without_error() {
        let (_directory, store) = store().await;
        checkpoint_line(&store, "v", 2).await;
        store.vacuum().await.unwrap();
        // Still writable after the rewrite.
        checkpoint_line(&store, "v2", 1).await;
    }

    #[tokio::test]
    async fn retention_deletes_only_call_records_past_the_cutoff() {
        let (_directory, store) = store().await;
        let conversation = "kept";
        checkpoint_line(&store, conversation, 1).await;
        let (now, day) = (1_793_000_000_000i64, 24 * 60 * 60 * 1000);
        let call = |id: &str, age_days: i64| (id.to_owned(), now - age_days * day);
        for (id, created) in [call("old-call", 120), call("fresh-call", 10)] {
            insert_call(&store, &id, created).await;
        }
        let settings = RetentionSettings {
            policy: RetentionPolicy::Days90,
            custom_days: 90,
        };
        let removed = store.prune_expired_calls(settings, now).await.unwrap();
        assert_eq!(removed, 1);
        let left = sqlx::query_scalar::<_, String>("SELECT call_id FROM llm_calls")
            .fetch_all(&store.pool)
            .await
            .unwrap();
        assert_eq!(left, vec!["fresh-call".to_owned()]);
        let details = sqlx::query_scalar::<_, String>("SELECT call_id FROM llm_call_requests")
            .fetch_all(&store.pool)
            .await
            .unwrap();
        assert_eq!(details, vec!["fresh-call".to_owned()]);
        // The conversation and its lineage stay.
        let checkpoints =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM conversation_checkpoints")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert!(checkpoints > 0);
    }

    /// The minimal row the llm_calls NOT NULL columns require, plus a request
    /// detail row so retention can be seen to take both.
    async fn insert_call(store: &Store, id: &str, created_at_ms: i64) {
        sqlx::query(
            "INSERT INTO llm_calls(call_id, run_id, conversation_id, provider_call_index,
                provider_type, provider_url, request_type, request_url, model_id,
                display_name, status, created_at_ms, message_count, tool_count,
                response_bytes, stream_event_count, detailed, fast)
             VALUES (?, 'run', 'conv', 0, 'test', 'http://x', 'chat', 'http://x/chat',
                'model', 'Model', 'ok', ?, 0, 0, 0, 0, 0, 0)",
        )
        .bind(id)
        .bind(created_at_ms)
        .execute(&store.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO llm_call_requests(call_id, headers_json, body_json, byte_count) VALUES (?, '{}', '{}', 2)")
            .bind(id)
            .execute(&store.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unlimited_retention_deletes_nothing() {
        let (_directory, store) = store().await;
        insert_call(&store, "ancient", 1).await;
        let settings = RetentionSettings {
            policy: RetentionPolicy::Unlimited,
            custom_days: 90,
        };
        assert_eq!(
            store
                .prune_expired_calls(settings, 1_793_000_000_000)
                .await
                .unwrap(),
            0
        );
    }

    #[test]
    fn retention_policies_map_to_their_cutoffs() {
        let now = 1_793_000_000_000i64;
        let day = 86_400_000i64;
        let cutoff = |policy, custom_days| {
            RetentionSettings {
                policy,
                custom_days,
            }
            .cutoff_ms(now)
        };
        assert_eq!(cutoff(RetentionPolicy::Days90, 7), Some(now - 90 * day));
        assert_eq!(cutoff(RetentionPolicy::Days180, 7), Some(now - 180 * day));
        assert_eq!(cutoff(RetentionPolicy::Custom, 30), Some(now - 30 * day));
        assert_eq!(cutoff(RetentionPolicy::Unlimited, 30), None);
        let default = RetentionSettings::default();
        assert_eq!(default.policy, RetentionPolicy::Days90);
        let invalid = RetentionSettings {
            policy: RetentionPolicy::Custom,
            custom_days: 0,
        }
        .checked();
        assert!(invalid.is_err(), "a custom policy rejects zero days");
        let too_long = RetentionSettings {
            policy: RetentionPolicy::Custom,
            custom_days: u32::MAX,
        }
        .checked();
        assert!(too_long.is_err());
        let valid = RetentionSettings {
            policy: RetentionPolicy::Custom,
            custom_days: 45,
        }
        .checked()
        .unwrap();
        assert_eq!(valid.custom_days, 45);
        assert!(
            RetentionSettings {
                policy: RetentionPolicy::Days90,
                custom_days: 0
            }
            .checked()
            .is_ok(),
            "only a custom policy validates its day count"
        );
    }

    #[tokio::test]
    async fn a_vacuum_reports_how_much_the_file_shrank() {
        let (directory, store) = store().await;
        for index in 0..40 {
            checkpoint_line(&store, &format!("conv-{index}"), 3).await;
        }
        // Leaves first, as the prune does: checkpoints reference each other,
        // and runs, tool rounds, anchors and messages pin them from outside.
        for table in [
            "tool_round_calls",
            "tool_rounds",
            "runs",
            "input_anchors",
            "checkpoint_messages",
            "messages",
            "conversation_checkpoints",
        ] {
            sqlx::query(&format!("DELETE FROM {table}"))
                .execute(&store.pool)
                .await
                .unwrap();
        }
        let file_bytes = || {
            std::fs::metadata(directory.path().join("test.db"))
                .unwrap()
                .len() as i64
        };
        let before = file_bytes();
        let reclaimed = store.compact().await.unwrap();
        let after = file_bytes();
        // The WAL holds recent writes until vacuum checkpoints it, so the file
        // measured just before can be smaller than the logical size vacuum starts from.
        assert!(reclaimed.bytes_before >= before);
        // The pool reopens the WAL after vacuum, so the file can grow by the
        // WAL header again; what matters is that the rewrite shrank the database.
        assert!(reclaimed.bytes_after <= after);
        assert!(
            reclaimed.bytes_after < reclaimed.bytes_before,
            "free pages must be returned to the filesystem: {} -> {}",
            reclaimed.bytes_before,
            reclaimed.bytes_after
        );
    }
}
