//! Runs embedded SQLite migrations with enough progress data to diagnose startup failures.
use std::{
    borrow::Cow,
    collections::HashSet,
    future::Future,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use sqlx::{
    migrate::{Migration, Migrator},
    Row, SqlitePool,
};

use crate::{Error, Result};

const MIGRATION_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const BASE_MIGRATION_STAGE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_MIGRATION_STAGE_TIMEOUT: Duration = Duration::from_secs(600);
const MIGRATION_BYTES_PER_EXTRA_MINUTE: u64 = 256 * 1024 * 1024;
const MIGRATION_CACHE_SIZE_KIB: i64 = -65_536; // 64 MiB page cache for index builds
const DEFAULT_CACHE_SIZE_KIB: i64 = -2_000;
const MIGRATION_BUSY_TIMEOUT_MS: i64 = 30_000;
const DEFAULT_BUSY_TIMEOUT_MS: i64 = 15_000;

static ALL_MIGRATIONS: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MigrationLineEndings {
    Lf,
    Crlf,
}

impl MigrationLineEndings {
    fn label(self) -> &'static str {
        match self {
            Self::Lf => "lf",
            Self::Crlf => "crlf",
        }
    }
}

#[derive(Debug)]
struct AppliedMigration {
    version: i64,
    description: String,
    success: bool,
    checksum: Vec<u8>,
    execution_time_ns: i64,
}

fn migrator_with_line_endings(line_endings: MigrationLineEndings) -> Migrator {
    let migrations = ALL_MIGRATIONS
        .iter()
        .map(|migration| {
            let lf_sql = migration.sql.replace("\r\n", "\n");
            let sql = match line_endings {
                MigrationLineEndings::Lf => lf_sql,
                MigrationLineEndings::Crlf => lf_sql.replace('\n', "\r\n"),
            };
            Migration::new(
                migration.version,
                migration.description.clone(),
                migration.migration_type,
                Cow::Owned(sql),
                migration.no_tx,
            )
        })
        .collect::<Vec<_>>();
    Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    }
}

fn history_matches(migrator: &Migrator, applied: &[AppliedMigration]) -> bool {
    applied.iter().all(|applied| {
        applied.success
            && migrator.iter().any(|known| {
                known.version == applied.version && known.checksum.as_ref() == applied.checksum
            })
    })
}

fn select_migrator(applied: &[AppliedMigration]) -> (Migrator, MigrationLineEndings) {
    let lf = migrator_with_line_endings(MigrationLineEndings::Lf);
    if history_matches(&lf, applied) {
        return (lf, MigrationLineEndings::Lf);
    }

    let crlf = migrator_with_line_endings(MigrationLineEndings::Crlf);
    if history_matches(&crlf, applied) {
        return (crlf, MigrationLineEndings::Crlf);
    }

    // Preserve SQLx's exact validation error for dirty, unknown, or genuinely modified history.
    (lf, MigrationLineEndings::Lf)
}

pub(super) async fn run(pool: &SqlitePool, database_path: &Path) -> Result<()> {
    tracing::info!("running database migrations with diagnostics");
    log_database_files(database_path);
    log_sqlite_state(pool).await?;

    let applied = load_applied_migrations(pool).await?;
    let (migrator, line_endings) = select_migrator(&applied);
    tracing::info!(
        line_endings = line_endings.label(),
        "selected database migration line endings"
    );
    let known_versions = migrator
        .iter()
        .map(|migration| migration.version)
        .collect::<HashSet<_>>();
    let applied_versions = applied
        .iter()
        .map(|migration| migration.version)
        .collect::<HashSet<_>>();
    let known = migrator
        .iter()
        .map(|migration| format!("{:04} {}", migration.version, migration.description))
        .collect::<Vec<_>>();
    let pending = migrator
        .iter()
        .filter(|migration| !applied_versions.contains(&migration.version))
        .map(|migration| format!("{:04} {}", migration.version, migration.description))
        .collect::<Vec<_>>();

    tracing::info!(known = ?known, "embedded database migrations");
    if applied.is_empty() {
        tracing::info!("no applied database migrations were found");
    } else {
        for migration in &applied {
            tracing::info!(
                version = migration.version,
                description = %migration.description,
                success = migration.success,
                execution_time_ns = migration.execution_time_ns,
                checksum_bytes = migration.checksum.len(),
                "applied database migration"
            );
        }
    }
    tracing::info!(pending = ?pending, pending_count = pending.len(), "pending database migrations");

    let invalid_history = applied.iter().any(|applied| {
        let Some(known) = migrator
            .iter()
            .find(|migration| migration.version == applied.version)
        else {
            return true;
        };
        !applied.success || known.checksum.as_ref() != applied.checksum
    }) || applied
        .iter()
        .any(|migration| !known_versions.contains(&migration.version));

    let stage_timeout = migration_stage_timeout(database_path);
    tracing::info!(
        database_size_bytes = database_footprint_bytes(database_path),
        stage_timeout_seconds = stage_timeout.as_secs(),
        "computed database migration timeout"
    );

    if invalid_history {
        tracing::error!(
            "database migration history is dirty, unknown, or has a checksum mismatch; running SQLx validation for the exact error"
        );
        return run_stage(
            "migration history validation",
            stage_timeout,
            migrator.run(pool),
        )
        .await;
    }

    let ran_migrations = !pending.is_empty();
    if ran_migrations {
        // Build indexes on a single dedicated connection with a 64 MiB
        // in-memory cache and a longer busy timeout so large Windows databases
        // finish quickly without disk-sort thrashing or lock races.
        let mut conn = pool.acquire().await?;
        apply_migration_pragmas(&mut conn).await?;
        let apply_result = async {
            for (index, migration) in migrator.iter().enumerate() {
                if applied_versions.contains(&migration.version) {
                    continue;
                }

                let stage = format!("{:04} {}", migration.version, migration.description);
                let prefix = Migrator {
                    migrations: Cow::Owned(migrator.iter().take(index + 1).cloned().collect()),
                    ignore_missing: true,
                    ..Migrator::DEFAULT
                };
                run_stage(&stage, stage_timeout, prefix.run(&mut *conn)).await?;
                log_database_files(database_path);
            }
            Ok::<(), Error>(())
        }
        .await;
        if let Err(error) = restore_runtime_pragmas(&mut conn).await {
            tracing::warn!(%error, "failed to restore SQLite pragmas after migration");
        }
        drop(conn);
        apply_result?;
        log_sqlite_state(pool).await?;
    }

    run_stage(
        "final migration history validation",
        stage_timeout,
        migrator.run(pool),
    )
    .await?;
    verify_database_integrity(pool, ran_migrations).await?;
    tracing::info!("database migrations completed");
    Ok(())
}

async fn apply_migration_pragmas(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    sqlx::query(&format!("PRAGMA cache_size = {MIGRATION_CACHE_SIZE_KIB}"))
        .execute(&mut *conn)
        .await?;
    sqlx::query(&format!(
        "PRAGMA busy_timeout = {MIGRATION_BUSY_TIMEOUT_MS}"
    ))
    .execute(&mut *conn)
    .await?;
    sqlx::query("PRAGMA temp_store = MEMORY")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn restore_runtime_pragmas(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    sqlx::query(&format!("PRAGMA cache_size = {DEFAULT_CACHE_SIZE_KIB}"))
        .execute(&mut *conn)
        .await?;
    sqlx::query(&format!("PRAGMA busy_timeout = {DEFAULT_BUSY_TIMEOUT_MS}"))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

fn database_footprint_bytes(database_path: &Path) -> u64 {
    let main_size = std::fs::metadata(database_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let wal_size = std::fs::metadata(sidecar_path(database_path, "-wal"))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    main_size.saturating_add(wal_size)
}

fn migration_stage_timeout_for_bytes(size_bytes: u64) -> Duration {
    let extra_chunks = size_bytes / MIGRATION_BYTES_PER_EXTRA_MINUTE;
    let extra = Duration::from_secs(extra_chunks.saturating_mul(60));
    BASE_MIGRATION_STAGE_TIMEOUT
        .saturating_add(extra)
        .min(MAX_MIGRATION_STAGE_TIMEOUT)
}

fn migration_stage_timeout(database_path: &Path) -> Duration {
    migration_stage_timeout_for_bytes(database_footprint_bytes(database_path))
}

async fn verify_database_integrity(pool: &SqlitePool, full_check: bool) -> Result<()> {
    let mut tx = pool.begin().await?;
    let violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&mut *tx)
        .await?;
    if let Some(first) = violations.first() {
        return Err(Error::Store(format!(
            "foreign_key_check: {} violations, first in {} referencing {}",
            violations.len(),
            first.try_get::<String, _>(0)?,
            first.try_get::<String, _>(2)?
        )));
    }
    // Full integrity_check scans every index cross-reference after schema changes;
    // routine launches without pending migrations use quick_check to avoid multi-
    // second cold-start stalls on large Windows databases.
    let pragma = if full_check {
        "PRAGMA integrity_check"
    } else {
        "PRAGMA quick_check"
    };
    let results: Vec<String> = sqlx::query_scalar(pragma).fetch_all(&mut *tx).await?;
    if results.as_slice() != ["ok"] {
        return Err(Error::Store(format!("{pragma}: {}", results.join("; "))));
    }
    tx.commit().await?;
    Ok(())
}

async fn run_stage<F>(stage: &str, stage_timeout: Duration, future: F) -> Result<()>
where
    F: Future<Output = std::result::Result<(), sqlx::migrate::MigrateError>>,
{
    run_stage_with_limits(stage, MIGRATION_HEARTBEAT_INTERVAL, stage_timeout, future).await
}

async fn run_stage_with_limits<F>(
    stage: &str,
    heartbeat_interval: Duration,
    stage_timeout: Duration,
    future: F,
) -> Result<()>
where
    F: Future<Output = std::result::Result<(), sqlx::migrate::MigrateError>>,
{
    let started = Instant::now();
    let mut heartbeat = tokio::time::interval(heartbeat_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let deadline = tokio::time::sleep(stage_timeout);
    tokio::pin!(deadline);
    tokio::pin!(future);

    tracing::info!(
        stage,
        timeout_seconds = stage_timeout.as_secs_f64(),
        "database migration stage started"
    );
    loop {
        tokio::select! {
            result = &mut future => {
                let elapsed_ms = started.elapsed().as_millis();
                return match result {
                    Ok(()) => {
                        tracing::info!(stage, elapsed_ms, "database migration stage completed");
                        Ok(())
                    }
                    Err(error) => {
                        tracing::error!(stage, elapsed_ms, %error, "database migration stage failed");
                        Err(error.into())
                    }
                };
            }
            _ = heartbeat.tick() => {
                tracing::warn!(
                    stage,
                    elapsed_ms = started.elapsed().as_millis(),
                    "database migration stage is still running; the database may be locked by another process"
                );
            }
            _ = &mut deadline => {
                let elapsed_seconds = started.elapsed().as_secs();
                tracing::error!(stage, elapsed_seconds, "database migration stage timed out");
                return Err(Error::MigrationTimeout {
                    stage: stage.to_owned(),
                    timeout_seconds: stage_timeout.as_secs(),
                });
            }
        }
    }
}

async fn load_applied_migrations(pool: &SqlitePool) -> Result<Vec<AppliedMigration>> {
    tracing::info!("reading database migration history");
    let table_exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master
            WHERE type = 'table' AND name = '_sqlx_migrations'
         )",
    )
    .fetch_one(pool)
    .await?;
    if table_exists == 0 {
        tracing::info!("database migration history table does not exist");
        return Ok(Vec::new());
    }

    let rows = sqlx::query(
        "SELECT version, description, success, checksum, execution_time
         FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(pool)
    .await?;
    tracing::info!(row_count = rows.len(), "database migration history loaded");
    rows.into_iter()
        .map(|row| {
            Ok(AppliedMigration {
                version: row.try_get("version")?,
                description: row.try_get("description")?,
                success: row.try_get("success")?,
                checksum: row.try_get("checksum")?,
                execution_time_ns: row.try_get("execution_time")?,
            })
        })
        .collect::<std::result::Result<Vec<_>, sqlx::Error>>()
        .map_err(Into::into)
}

async fn log_sqlite_state(pool: &SqlitePool) -> Result<()> {
    tracing::info!(
        pool_size = pool.size(),
        pool_idle = pool.num_idle(),
        "reading SQLite runtime state"
    );
    let sqlite_version: String = sqlx::query_scalar("SELECT sqlite_version()")
        .fetch_one(pool)
        .await?;
    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(pool)
        .await?;
    let locking_mode: String = sqlx::query_scalar("PRAGMA locking_mode")
        .fetch_one(pool)
        .await?;
    let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(pool)
        .await?;
    let busy_timeout_ms: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
        .fetch_one(pool)
        .await?;
    let schema_version: i64 = sqlx::query_scalar("PRAGMA schema_version")
        .fetch_one(pool)
        .await?;
    let user_version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(pool)
        .await?;
    let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(pool)
        .await?;
    let page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(pool)
        .await?;
    let freelist_count: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?;

    tracing::info!(
        %sqlite_version,
        %journal_mode,
        %locking_mode,
        foreign_keys,
        busy_timeout_ms,
        schema_version,
        user_version,
        page_size,
        page_count,
        freelist_count,
        "SQLite runtime state"
    );
    Ok(())
}

fn log_database_files(database_path: &Path) {
    tracing::info!(
        database_path = %database_path.display(),
        process_id = std::process::id(),
        "SQLite database files"
    );
    log_file("database", database_path);
    log_file("wal", &sidecar_path(database_path, "-wal"));
    log_file("shm", &sidecar_path(database_path, "-shm"));
    log_file("journal", &sidecar_path(database_path, "-journal"));
}

fn log_file(kind: &str, path: &Path) {
    match std::fs::metadata(path) {
        Ok(metadata) => tracing::info!(
            kind,
            path = %path.display(),
            exists = true,
            size_bytes = metadata.len(),
            readonly = metadata.permissions().readonly(),
            "SQLite file state"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => tracing::info!(
            kind,
            path = %path.display(),
            exists = false,
            "SQLite file state"
        ),
        Err(error) => {
            tracing::warn!(kind, path = %path.display(), %error, "failed to read SQLite file state")
        }
    }
}

fn sidecar_path(database_path: &Path, suffix: &str) -> PathBuf {
    let mut path = database_path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;

    #[test]
    fn normalized_checksums_match_the_baseline_lf_and_windows_crlf_migrations() {
        let lf = migrator_with_line_endings(MigrationLineEndings::Lf);
        let crlf = migrator_with_line_endings(MigrationLineEndings::Crlf);
        let lf_initial = lf.iter().find(|migration| migration.version == 1).unwrap();
        let crlf_initial = crlf
            .iter()
            .find(|migration| migration.version == 1)
            .unwrap();

        assert_eq!(
            hex::encode(lf_initial.checksum.as_ref()),
            "b3f95ace12f7e9938a65cbcd36575f13b29f1db9fb94cd95991d8347a63590fc4385f5d9a255f73a35cb73d7c73b6512"
        );
        assert_eq!(
            hex::encode(crlf_initial.checksum.as_ref()),
            "0d3ec376a78672879958c97dd09570bb87d132a6d8129ff8b3531991ff05ea5487540240602dca86ac3c7734d345a88f"
        );
    }

    #[tokio::test]
    async fn lf_and_crlf_baseline_histories_reopen_without_rewriting_checksums() {
        for line_endings in [MigrationLineEndings::Lf, MigrationLineEndings::Crlf] {
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            migrator_with_line_endings(line_endings)
                .run(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO service_settings(setting_key, value_json, updated_at_ms)
                 VALUES ('kept-before-reopen', 'true', 1)",
            )
            .execute(&pool)
            .await
            .unwrap();
            let checksum_before: Vec<u8> =
                sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 1")
                    .fetch_one(&pool)
                    .await
                    .unwrap();

            run(&pool, Path::new("line-ending-compatibility.db"))
                .await
                .unwrap();

            let checksum_after: Vec<u8> =
                sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 1")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let versions: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            let kept_rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM service_settings WHERE setting_key = 'kept-before-reopen'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let table_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name <> '_sqlx_migrations'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let index_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND sql IS NOT NULL AND name NOT LIKE 'sqlite_%'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();

            assert_eq!(checksum_after, checksum_before);
            assert_eq!(versions, vec![1, 2, 3]);
            assert_eq!(kept_rows, 1);
            assert_eq!(table_count, 16);
            assert_eq!(index_count, 16);
        }
    }

    #[tokio::test]
    async fn upgrade_backfills_call_agent_snapshot_and_preserves_rows() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        Migrator {
            migrations: Cow::Owned(
                ALL_MIGRATIONS
                    .iter()
                    .filter(|migration| migration.version == 1)
                    .cloned()
                    .collect(),
            ),
            ..Migrator::DEFAULT
        }
        .run(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO conversations(conversation_id, updated_at_ms)
             VALUES ('snapshot-conv', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let checkpoint: i64 = sqlx::query_scalar(
            "INSERT INTO conversation_checkpoints(conversation_id, state_digest, created_at_ms)
             VALUES ('snapshot-conv', zeroblob(32), 1) RETURNING checkpoint_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs(run_id, conversation_id, base_checkpoint_id, head_checkpoint_id,
                run_kind, subagent_kind, status, created_at_ms, updated_at_ms)
             VALUES ('snapshot-run', 'snapshot-conv', ?, ?, 'subagent', 'reviewer',
                'completed', 1, 1)",
        )
        .bind(checkpoint)
        .bind(checkpoint)
        .execute(&pool)
        .await
        .unwrap();
        for (call_id, run_id) in [("with-run", "snapshot-run"), ("without-run", "missing-run")] {
            sqlx::query(
                "INSERT INTO llm_calls(
                    call_id, run_id, conversation_id, provider_call_index, provider_type,
                    provider_url, request_type, request_url, model_id, display_name,
                    status, created_at_ms, message_count, tool_count
                ) VALUES (?, ?, 'snapshot-conv', 0, 'openai_chat', 'https://upstream.test',
                    'openai_chat', 'https://upstream.test', 'model', 'Model',
                    'completed', 1, 0, 0)",
            )
            .bind(call_id)
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO cursor_official_calls(
                request_id, attempt_id, conversation_id, model_id, status, received_at_ms
             ) VALUES ('official-before-upgrade', 1, 'snapshot-conv', 'model', 'completed', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        run(&pool, Path::new("upgrade.db")).await.unwrap();

        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT call_id, run_kind, subagent_kind FROM llm_calls ORDER BY call_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "with-run".to_string(),
                    Some("subagent".to_string()),
                    Some("reviewer".to_string()),
                ),
                ("without-run".to_string(), None, None),
            ]
        );
        let official: (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT run_kind, subagent_kind FROM cursor_official_calls
             WHERE request_id = 'official-before-upgrade'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(official, (None, None));
    }

    #[tokio::test]
    async fn reopening_refuses_a_dangling_message_reference() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let path = Path::new(":memory:");
        run(&pool, path).await.unwrap();
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO input_anchors VALUES ('missing','input',99,0)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&pool)
            .await
            .unwrap();
        let error = run(&pool, path).await.unwrap_err().to_string();
        assert!(
            error.contains("foreign_key_check") && error.contains("input_anchors"),
            "{error}"
        );
    }

    #[test]
    fn sqlite_sidecar_paths_preserve_the_database_path() {
        let database = Path::new(r"C:\Users\Test User\cursor-byok.db");
        assert_eq!(
            sidecar_path(database, "-wal"),
            PathBuf::from(r"C:\Users\Test User\cursor-byok.db-wal")
        );
    }

    #[tokio::test]
    async fn stalled_migration_stage_returns_a_timeout_error() {
        let result = run_stage_with_limits(
            "0001 baseline",
            Duration::from_millis(2),
            Duration::from_millis(10),
            std::future::pending(),
        )
        .await;

        assert!(matches!(
            result,
            Err(Error::MigrationTimeout { stage, .. })
                if stage == "0001 baseline"
        ));
    }

    #[test]
    fn migration_timeout_scales_with_database_size_and_caps_at_ten_minutes() {
        assert_eq!(
            migration_stage_timeout_for_bytes(0),
            Duration::from_secs(120)
        );
        assert_eq!(
            migration_stage_timeout_for_bytes(256 * 1024 * 1024),
            Duration::from_secs(180)
        );
        assert_eq!(
            migration_stage_timeout_for_bytes(1024 * 1024 * 1024),
            Duration::from_secs(360)
        );
        assert_eq!(
            migration_stage_timeout_for_bytes(10 * 1024 * 1024 * 1024),
            Duration::from_secs(600)
        );
    }

    #[tokio::test]
    async fn pending_migrations_expand_cache_for_index_builds_and_restore_defaults() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        apply_migration_pragmas(&mut conn).await.unwrap();
        let boosted_cache: i64 = sqlx::query_scalar("PRAGMA cache_size")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let boosted_busy: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(boosted_cache, MIGRATION_CACHE_SIZE_KIB);
        assert_eq!(boosted_busy, MIGRATION_BUSY_TIMEOUT_MS);

        restore_runtime_pragmas(&mut conn).await.unwrap();
        let restored_cache: i64 = sqlx::query_scalar("PRAGMA cache_size")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let restored_busy: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(restored_cache, DEFAULT_CACHE_SIZE_KIB);
        assert_eq!(restored_busy, DEFAULT_BUSY_TIMEOUT_MS);
    }

    #[tokio::test]
    async fn official_call_summary_schema_enforces_attempts_and_ranges() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        run(&pool, Path::new(":memory:")).await.unwrap();
        let columns: Vec<(String, String, i64, Option<String>, i64)> = sqlx::query_as(
            "SELECT name, type, \"notnull\", dflt_value, pk
             FROM pragma_table_info('cursor_official_calls') ORDER BY cid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let expected = [
            ("request_id", "TEXT", 1, None, 1),
            ("attempt_id", "INTEGER", 1, None, 0),
            ("conversation_id", "TEXT", 0, None, 0),
            ("model_id", "TEXT", 0, None, 0),
            ("status", "TEXT", 1, Some("'running'"), 0),
            ("request_bytes", "INTEGER", 1, Some("0"), 0),
            ("response_bytes", "INTEGER", 1, Some("0"), 0),
            ("response_event_count", "INTEGER", 1, Some("0"), 0),
            ("http_status", "INTEGER", 0, None, 0),
            ("received_at_ms", "INTEGER", 1, None, 0),
            ("first_response_at_ms", "INTEGER", 0, None, 0),
            ("finished_at_ms", "INTEGER", 0, None, 0),
            ("error_message", "TEXT", 0, None, 0),
            ("run_kind", "TEXT", 0, None, 0),
            ("subagent_kind", "TEXT", 0, None, 0),
        ];
        assert_eq!(columns.len(), expected.len());
        for (actual, expected) in columns.iter().zip(expected) {
            assert_eq!(
                (
                    actual.0.as_str(),
                    actual.1.as_str(),
                    actual.2,
                    actual.3.as_deref(),
                    actual.4
                ),
                expected
            );
        }
        sqlx::query(
            "INSERT INTO cursor_official_calls(
                request_id, attempt_id, status, received_at_ms
             ) VALUES ('valid', 1, 'running', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (label, sql) in [
            (
                "unknown status",
                "INSERT INTO cursor_official_calls(request_id, attempt_id, status, received_at_ms)
                 VALUES ('bad-status', 1, 'cancelled', 1)",
            ),
            (
                "negative attempt",
                "INSERT INTO cursor_official_calls(request_id, attempt_id, status, received_at_ms)
                 VALUES ('bad-attempt', -1, 'running', 1)",
            ),
            (
                "negative request size",
                "INSERT INTO cursor_official_calls(request_id, attempt_id, status, request_bytes, received_at_ms)
                 VALUES ('bad-request', 1, 'running', -1, 1)",
            ),
            (
                "negative response size",
                "INSERT INTO cursor_official_calls(request_id, attempt_id, status, response_bytes, received_at_ms)
                 VALUES ('bad-response', 1, 'running', -1, 1)",
            ),
            (
                "negative event count",
                "INSERT INTO cursor_official_calls(request_id, attempt_id, status, response_event_count, received_at_ms)
                 VALUES ('bad-events', 1, 'running', -1, 1)",
            ),
            (
                "low http status",
                "INSERT INTO cursor_official_calls(request_id, attempt_id, status, http_status, received_at_ms)
                 VALUES ('bad-http-low', 1, 'running', 99, 1)",
            ),
            (
                "high http status",
                "INSERT INTO cursor_official_calls(request_id, attempt_id, status, http_status, received_at_ms)
                 VALUES ('bad-http-high', 1, 'running', 1000, 1)",
            ),
        ] {
            assert!(sqlx::query(sql).execute(&pool).await.is_err(), "{label} was accepted");
        }
        assert!(sqlx::query(
            "INSERT INTO cursor_official_calls(request_id, status, received_at_ms)
             VALUES ('missing-attempt', 'running', 1)"
        )
        .execute(&pool)
        .await
        .is_err());
        sqlx::query(
            "INSERT INTO cursor_official_calls(
                request_id, attempt_id, status, http_status, received_at_ms
             ) VALUES ('null-http', 2, 'completed', NULL, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
    }

    async fn assert_detailed_storage_removed(pool: &SqlitePool) {
        for table in [
            "llm_call_requests",
            "llm_call_response_chunks",
            "cursor_run_traces",
            "cursor_run_trace_artifacts",
        ] {
            let exists: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)",
            )
            .bind(table)
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(exists, 0, "{table}");
        }
        let detailed_columns: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('llm_calls') WHERE name = 'detailed'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(detailed_columns, 0);
        let detailed_setting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM service_settings WHERE setting_key = 'llm_detailed_logging'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(detailed_setting, 0);
    }

    #[tokio::test]
    async fn fresh_schema_contains_only_retained_observability() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        run(&pool, Path::new(":memory:")).await.unwrap();
        assert_detailed_storage_removed(&pool).await;
        let summary_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cursor_official_calls")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(summary_rows, 0);
    }
}
