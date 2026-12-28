//! Exercises Moonshot's local API contract on synthetic calls and a temporary store.
// Managed paths follow HOME on Unix. Windows uses the user profile folder, so
// run these integration tests on the Unix CI job until it supports a root override.
#![cfg(unix)]

use std::{env, ffi::OsStr, path::Path, process::Command, sync::Arc, time::Duration};

use axum::{
    body::{to_bytes, Body},
    http::{header, Method, Request, StatusCode},
    response::Response,
    Router,
};
use cursor_server::{
    control::{api_router, ControlService},
    model::{ModelConfig, NewLlmCall, ProviderType, Usage},
    network::NetworkClients,
    provider::ProviderRouter,
    store::Store,
};
use serde_json::{json, Value};
use sqlx::Row;
use tower::ServiceExt;

const PREFIX: &str = "/__byok-api__/api";
const VERSION: &str = "1.2.0";
const SYNTHETIC_KEY: &str = "fixture-private-model-passphrase";
const SYNTHETIC_HEADER: &str = "fixture-opaque-gateway-proof";

fn run_in_isolated_home(test: &str) -> bool {
    const CHILD_TEST: &str = "BYOK_MOONSHOT_FIXTURE_CHILD";
    if env::var_os(CHILD_TEST).as_deref() == Some(OsStr::new(test)) {
        let home = env::var_os("HOME").expect("fixture subprocess has a HOME");
        assert_eq!(dirs::home_dir().as_deref(), Some(Path::new(&home)));
        return true;
    }

    // A temporary database alone is not enough: constructing the control
    // service also initializes paths used by the runtime and Cursor harness.
    let home = cursor_server::store::testing::TestTempDir::new("home");
    let result = Command::new(env::current_exe().unwrap())
        .args(["--exact", test])
        .env(CHILD_TEST, test)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_CACHE_HOME", home.path().join(".cache"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && stdout.contains("1 passed"),
        "isolated fixture {test} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&result.stderr),
    );
    false
}

struct Fixture {
    _directory: cursor_server::store::testing::TempDbDir,
    store: Store,
    router: Router,
}

impl Fixture {
    async fn new() -> Self {
        let directory = cursor_server::store::testing::TempDbDir::new();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("moonshot.db").display()
        ))
        .await
        .unwrap();
        let router = self::router(&store);
        Self {
            _directory: directory,
            store,
            router,
        }
    }
}

fn router(store: &Store) -> Router {
    let clients = NetworkClients::new(store.clone());
    let provider = Arc::new(ProviderRouter::new(
        store.clone(),
        clients.clone(),
        Duration::from_secs(2),
        Duration::from_millis(30),
    ));
    let control =
        ControlService::new(store.clone(), provider.clone(), clients, VERSION.into()).unwrap();
    api_router(control)
}

async fn send(
    router: &Router,
    method: Method,
    path: &str,
    body: Option<Value>,
    foreign: bool,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("{PREFIX}{path}"))
        .header(header::HOST, "127.0.0.1:3001")
        .header(
            "sec-fetch-site",
            if foreign { "cross-site" } else { "same-origin" },
        );
    let body = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&body).unwrap())
        }
        None => Body::empty(),
    };
    router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

async fn json_response(response: Response, status: StatusCode) -> Value {
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), 1_048_576).await.unwrap();
    assert_eq!(
        actual,
        status,
        "unexpected response status: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn request(router: &Router, method: Method, path: &str, body: Option<Value>) -> Value {
    let response = send(router, method, path, body, false).await;
    if response.status() != StatusCode::OK {
        eprintln!("Moonshot fixture route failed: {path}");
    }
    json_response(response, StatusCode::OK).await
}

async fn model(store: &Store, name: &str) -> ModelConfig {
    store.create_model(&serde_json::from_value(json!({
        "type": "openai", "display_name": name, "model_id": name, "tooltip_data": name,
        "base_url": "http://127.0.0.1:1", "api_key": SYNTHETIC_KEY, "openai_endpoint": "/v1/responses",
        "custom_headers_enabled": true, "custom_headers": {"x-gateway-proof": SYNTHETIC_HEADER}
    })).unwrap()).await.unwrap()
}

#[tokio::test]
async fn every_new_method_is_protected_by_the_same_origin_gate() {
    if !run_in_isolated_home("every_new_method_is_protected_by_the_same_origin_gate") {
        return;
    }
    let fixture = Fixture::new().await;
    for (method, path) in [
        (Method::GET, "/snapshot"),
        (Method::GET, "/llm-calls/call/flame"),
        (Method::GET, "/conversations/conv/cost"),
    ] {
        let response = send(&fixture.router, method, path, None, true).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
}

async fn recorded_call(store: &Store, model: &ModelConfig, id: &str, status: &str, ttft: i64) {
    let model_type = ProviderType::OpenAiResponses;
    store
        .start_llm_call(&NewLlmCall {
            call_id: id.into(),
            run_id: "fixture-run".into(),
            conversation_id: "fixture".into(),
            provider_call_index: 0,
            model_hash: model.model_hash.clone(),
            provider_type: model_type,
            request_type: model_type,
            model_id: model.model_id.clone(),
            provider_url: "https://fixture.invalid".into(),
            request_url: "https://fixture.invalid/v1".into(),
            display_name: model.display_name.clone(),
            reasoning_effort: None,
            fast: false,
            message_count: 1,
            tool_count: 0,
        })
        .await
        .unwrap();
    let failed = status == "error";
    store
        .record_llm_response_headers(id, 10, if failed { 429 } else { 200 })
        .await
        .unwrap();
    store
        .record_llm_usage(
            id,
            Usage {
                input_tokens: Some(1000),
                cache_read_tokens: Some(800),
                cache_write_tokens: Some(0),
                output_tokens: Some(100),
                total_tokens: Some(1150),
                ..Usage::default()
            },
        )
        .await
        .unwrap();
    store.record_llm_first_valid_response(id, 15).await.unwrap();
    store.record_llm_first_text(id, ttft).await.unwrap();
    let error_message = failed.then(|| {
        format!(
            "fixture throttle Bearer fixture-history-token; {SYNTHETIC_KEY}; header={SYNTHETIC_HEADER}; api_key=fixture-obsolete-custom"
        )
    });
    store
        .finish_llm_call(
            id,
            status,
            None,
            100,
            failed.then_some("provider"),
            error_message.as_deref(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn flame_cost_and_snapshot_keep_timing_costs_and_hide_credentials() {
    if !run_in_isolated_home("flame_cost_and_snapshot_keep_timing_costs_and_hide_credentials") {
        return;
    }
    let Fixture {
        _directory,
        store,
        router: api,
        ..
    } = Fixture::new().await;
    let model = model(&store, "Fixture Model").await;
    sqlx::query("UPDATE model_configs SET group_name = ? WHERE model_hash = ?")
        .bind("https://fixture.invalid/group?access=fixture-group-credential")
        .bind(&model.model_hash)
        .execute(store.pool())
        .await
        .unwrap();
    recorded_call(&store, &model, "failed-call", "error", 20).await;
    recorded_call(&store, &model, "completed-call", "completed", 40).await;
    sqlx::query(
        "INSERT INTO model_prices(provider_url, model_id, input_per_million, output_per_million, currency, updated_at_ms)
         VALUES ('https://fixture.invalid', ?, 2, 5, 'USD', 0)"
    ).bind(&model.model_id).execute(store.pool()).await.unwrap();
    let failed_flame = request(&api, Method::GET, "/llm-calls/failed-call/flame", None).await;
    assert_eq!(failed_flame["status"], "failed");
    assert_eq!(failed_flame["ttfr_ms"], 15);
    assert_eq!(
        failed_flame["phases"].as_array().unwrap().last().unwrap(),
        &json!({
            "name":"stream","start_ms":20,"end_ms":100,"duration_ms":80
        })
    );
    assert!(failed_flame.get("chunks").is_none());
    assert!(failed_flame.get("detailed").is_none());
    let completed_flame = request(&api, Method::GET, "/llm-calls/completed-call/flame", None).await;
    assert_eq!(completed_flame["status"], "completed");
    assert!(!completed_flame["phases"].as_array().unwrap().is_empty());

    let cost = request(&api, Method::GET, "/conversations/fixture/cost", None).await;
    assert_eq!(cost["run_count"], 1);
    assert_eq!(cost["call_count"], 2);
    assert_eq!(cost["total_input_tokens"], 2000);
    assert_eq!(cost["cache_hit_ratio"], 0.8);
    assert_eq!(cost["costs_by_currency"][0]["currency"], "USD");
    assert!((cost["costs_by_currency"][0]["total_cost"].as_f64().unwrap() - 0.005).abs() < 1e-12);
    assert!(!cost.to_string().contains("fixture-obsolete-custom"));
    assert!(!cost.to_string().contains("fixture-history-token"));
    assert!(!cost.to_string().contains(SYNTHETIC_HEADER));

    let snapshot = request(&api, Method::GET, "/snapshot", None).await;
    assert_eq!(snapshot["version"], VERSION);
    assert_eq!(snapshot["activity"]["calls_24h"], 2);
    assert_eq!(
        snapshot["activity"]["top_errors_24h"][0]["error_kind"],
        "rate_limit"
    );
    assert_eq!(snapshot["providers"][0]["p50_ttft_ms_24h"], 20);
    assert_eq!(snapshot["providers"][0]["p95_ttft_ms_24h"], 40);
    assert_eq!(snapshot["providers"][0]["total_tokens_24h"], 2300);
    assert!(snapshot.get("gates").is_none());
    assert!(snapshot["service"].get("trace_dropped_events").is_none());
    for secret in [
        SYNTHETIC_KEY,
        SYNTHETIC_HEADER,
        "fixture-history-token",
        "fixture-obsolete-custom",
        "fixture-group-credential",
    ] {
        assert!(
            !snapshot.to_string().contains(secret),
            "snapshot leaked a fixture credential"
        );
    }
    for path in ["/llm-calls/missing/flame", "/conversations/missing/cost"] {
        assert_eq!(
            send(&api, Method::GET, path, None, false).await.status(),
            StatusCode::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn tool_model_lookup_uses_the_new_index() {
    if !run_in_isolated_home("tool_model_lookup_uses_the_new_index") {
        return;
    }
    let fixture = Fixture::new().await;
    // Use a populated table: the bundled planner can prefer a scan for a
    // brand-new database with no statistics for this index.
    let mut conn = fixture.store.pool().acquire().await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO conversations(conversation_id, updated_at_ms) VALUES ('plan', 0);
         INSERT INTO conversation_checkpoints(conversation_id, state_digest, created_at_ms)
             VALUES ('plan', zeroblob(32), 0);
         INSERT INTO runs(run_id, conversation_id, base_checkpoint_id, head_checkpoint_id,
                          run_kind, status, created_at_ms, updated_at_ms)
             VALUES ('run', 'plan', 1, 1, 'root', 'completed', 0, 0);
         INSERT INTO tool_rounds(round_id, run_id, base_checkpoint_id, assistant_json,
                                 status, created_at_ms, updated_at_ms)
             VALUES ('round', 'run', 1, '{}', 'settled', 0, 0);
         WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<200)
         INSERT INTO tool_round_calls(round_id, call_index, call_id, model_call_id,
                                     name, arguments_json, status)
             SELECT 'round', n, 'tool-' || n, 'call-' || n, 'Fixture', '{}', 'completed'
             FROM ids;
         ANALYZE",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    let rows = sqlx::query(
        "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM tool_round_calls tc
         CROSS JOIN tool_rounds tr USING (round_id)
         WHERE tc.model_call_id = ? AND tr.run_id = 'run'",
    )
    .bind("fixture")
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    let plan = rows
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>();
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(fixture.store.pool())
            .await
            .unwrap();
    assert!(applied.contains(&15), "migration not embedded: {applied:?}");
    assert!(
        plan.iter().any(|detail| detail.contains("SEARCH")
            && detail.contains("idx_tool_round_calls_model_call_id")),
        "{plan:?}"
    );
}
