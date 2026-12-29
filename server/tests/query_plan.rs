//! Guards access paths for conversation history and maintenance queries.
use cursor_server::store::Store;
use sqlx::{Row, SqlitePool};

async fn plan(pool: &SqlitePool, sql: &str, bindings: &[&str]) -> String {
    let explain = format!("EXPLAIN QUERY PLAN {sql}");
    let mut query = sqlx::query(&explain);
    for value in bindings {
        query = query.bind(*value);
    }
    query
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn latest_conversation_calls_seek_in_final_order() {
    let dir = cursor_server::store::testing::TempDbDir::new();
    let store = Store::connect(&format!(
        "sqlite://{}",
        dir.path().join("plans.db").display()
    ))
    .await
    .unwrap();
    let installed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE type='index' AND name='llm_calls_conversation_created'").fetch_one(store.pool()).await.unwrap();
    assert_eq!(
        installed, 1,
        "fresh Store is missing the llm_calls_conversation_created index"
    );
    // Seed realistic multi-conversation fan-out and ANALYZE so SQLite never
    // treats an empty table as cheaper to full-scan than to seek the index.
    sqlx::raw_sql(
        "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<200)
         INSERT INTO llm_calls(
             call_id, run_id, conversation_id, provider_call_index, model_hash,
             provider_type, provider_url, request_type, request_url, model_id, display_name,
             status, created_at_ms, request_started_at_ms, queue_ms, message_count, tool_count,
             usage_json
         )
         SELECT 'call-' || n, 'run-' || n, 'conv-' || (n % 50), 0, 'model-' || (n % 5),
                'openai', 'https://api.example.test', 'openai_responses', 'https://api.example.test',
                'gpt-test', 'GPT Test', 'completed', n * 1000, n * 1000, 0, 2, 0,
                '{\"context_input_tokens\":100}'
         FROM ids;
         ANALYZE",
    )
    .execute(store.pool())
    .await
    .unwrap();
    for (projection, extra, binds) in [
        ("model_id, display_name", "", vec!["conv-1"]),
        ("model_hash", "AND status != 'cancelled'", vec!["conv-1"]),
        (
            "usage_json, message_count",
            "AND model_hash = ? AND json_extract(usage_json, '$.context_input_tokens') > 0",
            vec!["conv-1", "model-1"],
        ),
    ] {
        let sql = format!("SELECT {projection} FROM llm_calls WHERE conversation_id = ? AND call_id NOT LIKE '%:vision' {extra} ORDER BY created_at_ms DESC, rowid DESC LIMIT 1");
        let detail = plan(store.pool(), &sql, &binds).await;
        assert!(
            detail.contains("llm_calls_conversation_created")
                && !detail.contains("TEMP B-TREE")
                && !detail.contains("SCAN llm_calls"),
            "{detail}"
        );
    }
}

#[tokio::test]
async fn history_load_seeks_each_persistent_table() {
    let dir = cursor_server::store::testing::TempDbDir::new();
    let store = Store::connect(&format!(
        "sqlite://{}",
        dir.path().join("plans.db").display()
    ))
    .await
    .unwrap();
    // An empty database has no statistics about fan-out across unrelated histories.
    sqlx::raw_sql("WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<1000)
        INSERT INTO conversations(conversation_id, updated_at_ms) SELECT n,0 FROM ids;
        INSERT INTO conversation_checkpoints(conversation_id,state_digest,created_at_ms)
        SELECT conversation_id,zeroblob(32),0 FROM conversations;
        INSERT INTO messages SELECT conversation_id,'m','user','user','{}',NULL,0 FROM conversations;
        INSERT INTO checkpoint_messages SELECT checkpoint_id,0,conversation_id,'m' FROM conversation_checkpoints;
        ANALYZE").execute(store.pool()).await.unwrap();
    let detail = plan(
        store.pool(),
        cursor_server::store::CHECKPOINT_MESSAGES_SQL,
        &["1"],
    )
    .await;
    for step in [
        "SEARCH conversation_checkpoints ",
        "SEARCH r ",
        "SEARCH rm ",
        "SEARCH m ",
    ] {
        assert!(detail.contains(step), "{detail}");
    }
}

#[tokio::test]
async fn retention_seeks_by_time() {
    let dir = cursor_server::store::testing::TempDbDir::new();
    let store = Store::connect(&format!(
        "sqlite://{}",
        dir.path().join("plans.db").display()
    ))
    .await
    .unwrap();
    let retention = plan(
        store.pool(),
        "DELETE FROM llm_calls WHERE created_at_ms < ?",
        &["10"],
    )
    .await;
    assert!(
        retention.contains("llm_calls_created") && !retention.contains("SCAN llm_calls"),
        "{retention}"
    );
}

#[tokio::test]
async fn narrow_overview_window_seeks_calls_by_creation_time() {
    let dir = cursor_server::store::testing::TempDbDir::new();
    let store = Store::connect(&format!(
        "sqlite://{}",
        dir.path().join("plans.db").display()
    ))
    .await
    .unwrap();
    let predicate = cursor_server::store::overview_filter_predicate(true, true, false);
    let sql = format!("SELECT SUM(c.output_tokens) FROM llm_calls c WHERE {predicate}");
    let rows = sqlx::query(&format!("EXPLAIN QUERY PLAN {sql}"))
        .bind("model-test-")
        .bind(20_i64)
        .bind(30_i64)
        .fetch_all(store.pool())
        .await
        .unwrap();
    let details: Vec<String> = rows.iter().map(|row| row.get("detail")).collect();
    assert!(
        details
            .iter()
            .any(|s| s.contains("SEARCH c ") && s.contains("created_at_ms")),
        "{details:?}"
    );
}
