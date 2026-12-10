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
    model::{
        ModelConfig, ModelInvocation, ModelRequest, ModelSpec, NewLlmCall, PromptSpec,
        ProviderType, Usage,
    },
    network::NetworkClients,
    plugin::{PluginRegistry, PluginRuntime},
    provider::{acp::AcpPool, fault::FaultRegistry, ModelEvent, Provider, ProviderRouter},
    remote::RemoteControl,
    store::{ExternalApiSettings, Store},
    Error,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sqlx::Row;
use tokio_util::sync::CancellationToken;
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
    let home = tempfile::tempdir().unwrap();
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
    _directory: tempfile::TempDir,
    store: Store,
    provider: Arc<ProviderRouter>,
    router: Router,
}

impl Fixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("moonshot.db").display()
        ))
        .await
        .unwrap();
        let (provider, router) = self::router(&store);
        Self {
            _directory: directory,
            store,
            provider,
            router,
        }
    }
}

fn router(store: &Store) -> (Arc<ProviderRouter>, Router) {
    let plugins_runtime = PluginRuntime::managed().unwrap();
    let plugins =
        PluginRegistry::managed(store.clone(), plugins_runtime.clone(), VERSION.into()).unwrap();
    let clients = NetworkClients::new(store.clone());
    let acp = Arc::new(AcpPool::managed(store.clone(), VERSION).unwrap());
    let remote = RemoteControl::new(
        store.clone(),
        plugins.clone(),
        Default::default(),
        Default::default(),
    );
    let faults = FaultRegistry::default();
    let provider = Arc::new(
        ProviderRouter::new(
            store.clone(),
            plugins.clone(),
            clients.clone(),
            acp.clone(),
            None,
            Duration::from_secs(2),
            Duration::from_millis(30),
        )
        .with_faults(faults.clone()),
    );
    let control = ControlService::new(
        store.clone(),
        provider.clone(),
        acp,
        plugins_runtime,
        plugins,
        clients,
        remote,
        VERSION.into(),
    )
    .unwrap()
    .with_faults(faults);
    (provider, api_router(control))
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

fn invocation(hash: &str, call_id: &str) -> ModelInvocation {
    ModelInvocation {
        call_id: call_id.into(),
        run_id: "drill-run".into(),
        conversation_id: "drill".into(),
        provider_call_index: 0,
        request: ModelRequest {
            prompt: PromptSpec {
                instructions: String::new(),
                tools: Vec::new(),
            },
            model: ModelSpec::new(hash),
            history: Vec::new(),
        },
    }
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
        (Method::GET, "/conversations/conv/diagnostic-pack"),
        (Method::GET, "/provider/faults"),
        (Method::PUT, "/provider/faults"),
        (Method::DELETE, "/provider/faults/hash"),
        (Method::POST, "/provider/faults/clear"),
        (Method::GET, "/provider/presets"),
        (Method::POST, "/provider/presets"),
        (Method::PUT, "/provider/presets/id"),
        (Method::DELETE, "/provider/presets/id"),
        (Method::POST, "/provider/presets/id/activate"),
    ] {
        let response = send(&fixture.router, method, path, None, true).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test]
async fn fault_edits_share_the_provider_registry_and_restart_clears_it() {
    if !run_in_isolated_home("fault_edits_share_the_provider_registry_and_restart_clears_it") {
        return;
    }
    let Fixture {
        _directory,
        store,
        provider,
        router: api,
    } = Fixture::new().await;
    let model = model(&store, "faultable").await;
    let path = "/provider/faults";
    let put = |mode| {
        json!({
            "model_hash": model.model_hash, "mode": mode, "status_code": 429, "after_ms": 0,
            "message": format!("fixture throttled {SYNTHETIC_KEY}")
        })
    };
    assert_eq!(
        request(&api, Method::GET, path, None).await,
        json!({"rules":[]})
    );
    json_response(
        send(
            &api,
            Method::PUT,
            path,
            Some(json!({
                "model_hash": model.model_hash, "mode": "error", "status_code": 200
            })),
            false,
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let saved = request(&api, Method::PUT, path, Some(put("error"))).await;
    assert_eq!(saved["rules"][0]["hit_count"], 0);
    assert!(!saved.to_string().contains(SYNTHETIC_KEY));
    let events = provider
        .stream(
            invocation(&model.model_hash, "error-call"),
            CancellationToken::new(),
        )
        .collect::<Vec<_>>()
        .await;
    assert!(
        matches!(&events[..], [Err(Error::Provider(text))] if text.contains("429") && text.contains("fixture throttled") && !text.contains(SYNTHETIC_KEY))
    );
    assert_eq!(
        store
            .llm_call("error-call")
            .await
            .unwrap()
            .unwrap()
            .http_status,
        Some(429)
    );

    request(&api, Method::PUT, path, Some(put("timeout"))).await;
    let cancellation = CancellationToken::new();
    let mut stream = provider.stream(
        invocation(&model.model_hash, "timeout-call"),
        cancellation.clone(),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .is_err()
    );
    cancellation.cancel();
    assert!(tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        store
            .llm_call("timeout-call")
            .await
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );

    request(&api, Method::PUT, path, Some(put("garbage"))).await;
    let events = provider
        .stream(
            invocation(&model.model_hash, "garbage-call"),
            CancellationToken::new(),
        )
        .collect::<Vec<_>>()
        .await;
    assert!(matches!(events.first(), Some(Ok(ModelEvent::Start { .. }))));
    assert!(matches!(events.last(), Some(Err(Error::Protocol(_)))));
    assert_eq!(
        request(&api, Method::GET, path, None).await["rules"][0]["hit_count"],
        3
    );

    let (_, restarted) = self::router(&store);
    assert_eq!(
        request(&restarted, Method::GET, path, None).await,
        json!({"rules":[]})
    );
    let removed = request(
        &api,
        Method::DELETE,
        &format!("{path}/{}", model.model_hash),
        None,
    )
    .await;
    assert_eq!(removed, json!({"rules":[]}));
    request(&api, Method::PUT, path, Some(put("error"))).await;
    assert_eq!(
        request(&api, Method::POST, &format!("{path}/clear"), None).await,
        json!({"rules":[]})
    );
}

#[tokio::test]
async fn activating_a_preset_moves_its_models_first_and_persists_the_selection() {
    if !run_in_isolated_home(
        "activating_a_preset_moves_its_models_first_and_persists_the_selection",
    ) {
        return;
    }
    let Fixture {
        _directory,
        store,
        router: api,
        ..
    } = Fixture::new().await;
    let a = model(&store, "A").await;
    let b = model(&store, "B").await;
    let c = model(&store, "C").await;
    let path = "/provider/presets";
    let original = store
        .models()
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.model_hash)
        .collect::<Vec<_>>();
    let initial = request(&api, Method::GET, path, None).await;
    assert_eq!(initial, json!({"presets":[],"active_preset_id":null}));
    let created = request(
        &api,
        Method::POST,
        path,
        Some(json!({
            "name": "Quick", "model_hashes": [c.model_hash]
        })),
    )
    .await;
    let id = created["preset"]["id"].as_str().unwrap();
    let item = format!("{path}/{id}");
    let edited = request(&api, Method::PUT, &item, Some(json!({
        "name": "Quick and Deep", "note": "fixture", "model_hashes": [b.model_hash, c.model_hash]
    }))).await;
    assert_eq!(edited["preset"]["note"], "fixture");
    let activated = request(&api, Method::POST, &format!("{item}/activate"), None).await;
    assert_eq!(activated["active_preset_id"], id);
    let expected = vec![b.model_hash, c.model_hash, a.model_hash];
    assert_ne!(original, expected);
    assert_eq!(activated["applied_model_hashes"], json!(expected));
    assert_eq!(
        store
            .models()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.model_hash)
            .collect::<Vec<_>>(),
        expected
    );

    let (_, restarted) = self::router(&store);
    assert_eq!(
        request(&restarted, Method::GET, path, None).await["active_preset_id"],
        id
    );
    let renamed = request(
        &restarted,
        Method::PUT,
        &item,
        Some(json!({
            "name": "Renamed", "model_hashes": [&expected[0], &expected[1]]
        })),
    )
    .await;
    assert_eq!(renamed["active_preset_id"], id);
    let edited_order = request(
        &restarted,
        Method::PUT,
        &item,
        Some(json!({
            "name": "Renamed", "model_hashes": [&expected[1], &expected[0]]
        })),
    )
    .await;
    assert!(edited_order["active_preset_id"].is_null());
    let applied = request(&restarted, Method::POST, &format!("{item}/activate"), None).await;
    assert_eq!(
        applied["applied_model_hashes"],
        json!([&expected[1], &expected[0], &expected[2]])
    );
    assert_eq!(
        request(&restarted, Method::DELETE, &item, None).await,
        initial
    );
}

async fn recorded_call(
    store: &Store,
    model: &ModelConfig,
    id: &str,
    detailed: bool,
    status: &str,
    ttft: i64,
) {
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
            request_url: if detailed {
                "https://old-user:old-pass@fixture.invalid/v1?secret=fixture-query-value"
            } else {
                "https://fixture.invalid/v1?token=fixture-completed-token"
            }
            .into(),
            display_name: model.display_name.clone(),
            reasoning_effort: None,
            fast: false,
            message_count: 1,
            tool_count: 0,
            detailed,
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
                total_tokens: if detailed { Some(1150) } else { None },
                ..Usage::default()
            },
        )
        .await
        .unwrap();
    store.record_llm_first_valid_response(id, 15).await.unwrap();
    store.record_llm_first_text(id, ttft).await.unwrap();
    store
        .finish_llm_call(
            id,
            status,
            None,
            100,
            failed.then_some("provider"),
            failed.then_some(
                "fixture throttle Bearer fixture-history-token; fixture-obsolete-custom",
            ),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn flame_cost_and_snapshot_keep_the_frozen_fields_and_hide_credentials() {
    if !run_in_isolated_home("flame_cost_and_snapshot_keep_the_frozen_fields_and_hide_credentials")
    {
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
    store.set_detailed_logging(true).await.unwrap();
    store
        .set_external_api_settings(ExternalApiSettings {
            enabled: true,
            api_key: "fixture-local-auth-value".into(),
        })
        .await
        .unwrap();
    recorded_call(&store, &model, "detailed", true, "error", 20).await;
    recorded_call(&store, &model, "summary", false, "completed", 40).await;
    store.record_llm_request(
        "detailed",
        &json!({
            "content-type":"application/json",
            "authorization": "Bearer fixture-obsolete-auth",
            "Cookie": "sid=fixture-cookie-1; uid=fixture-cookie-2",
            "x-private-key": "fixture-obsolete-custom"
        }),
        &json!({"prompt": format!("visible fixture input {SYNTHETIC_KEY}"), "apiKey":"fixture-request-secret"}),
        true,
    ).await.unwrap();
    store
        .record_llm_chunk("detailed", 1, 12, b"data: \"fixture-obsolete-", true)
        .await
        .unwrap();
    store
        .record_llm_chunk("detailed", 2, 19, b"custom\"\n\n", true)
        .await
        .unwrap();

    assert!(store
        .start_cursor_trace_if_detailed("standalone-trace", Some("fixture"), "local_byok", None)
        .await
        .unwrap());
    store
        .append_cursor_trace_request(
            "standalone-trace",
            "fixture-event",
            "cursor_client",
            b"\x00fixture-opaque-blob",
            &json!({"headers": {"Cookie": "fixture-trace-cookie"}, "note": SYNTHETIC_HEADER}),
        )
        .await
        .unwrap();
    store
        .add_cursor_trace_response_chunk(
            "standalone-trace",
            "byok_server",
            b"harmless event fixture-completed-token",
        )
        .await
        .unwrap();
    store
        .append_cursor_trace_artifact(
            "standalone-trace",
            "fixture-json",
            "byok_server",
            br#"{"responseHeaders":{"X-Device-Proof":"fixture-historical-proof","Cookie":["sid=fixture-cookie-array; scope=local"]},"idToken":91234567831}"#,
            &json!({}),
        )
        .await
        .unwrap();
    store
        .finish_cursor_trace("standalone-trace", None)
        .await
        .unwrap();
    let persisted = store
        .cursor_trace_artifacts("standalone-trace")
        .await
        .unwrap();
    assert_eq!(
        persisted
            .iter()
            .map(|artifact| artifact.seq)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert!(persisted[1].metadata["received_offset_ms"]
        .as_i64()
        .is_some());

    sqlx::query(
        "INSERT INTO model_prices(provider_url, model_id, input_per_million, output_per_million, currency, updated_at_ms)
         VALUES ('https://fixture.invalid', ?, 2, 5, 'USD', 0)"
    ).bind(&model.model_id).execute(store.pool()).await.unwrap();
    let detail_flame = request(&api, Method::GET, "/llm-calls/detailed/flame", None).await;
    assert_eq!(detail_flame["status"], "failed");
    assert_eq!(detail_flame["ttfr_ms"], 15);
    assert_eq!(
        detail_flame["chunks"][1],
        json!({"seq":2,"offset_ms":19,"delta_ms":7,"bytes":9})
    );
    assert_eq!(
        detail_flame["phases"].as_array().unwrap().last().unwrap(),
        &json!({
            "name":"stream","start_ms":20,"end_ms":100,"duration_ms":80
        })
    );
    let summary = request(&api, Method::GET, "/llm-calls/summary/flame", None).await;
    assert_eq!(summary["chunks"], json!([]));
    assert!(!summary["phases"].as_array().unwrap().is_empty());

    let cost = request(&api, Method::GET, "/conversations/fixture/cost", None).await;
    assert_eq!(cost["run_count"], 1);
    assert_eq!(cost["call_count"], 2);
    assert_eq!(cost["total_input_tokens"], 2000);
    assert_eq!(cost["cache_hit_ratio"], 0.8);
    assert!(!cost.to_string().contains("fixture-obsolete-custom"));
    assert_eq!(cost["costs_by_currency"][0]["currency"], "USD");
    assert!((cost["costs_by_currency"][0]["total_cost"].as_f64().unwrap() - 0.005).abs() < 1e-12);

    let pack = send(
        &api,
        Method::GET,
        "/conversations/fixture/diagnostic-pack",
        None,
        false,
    )
    .await;
    assert_eq!(pack.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        pack.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"diagnostic-fixture.json\""
    );
    let pack = json_response(pack, StatusCode::OK).await;
    assert_eq!(pack["redacted"], true);
    assert_eq!(pack["traces"].as_array().unwrap().len(), 1);
    assert_eq!(pack["calls"].as_array().unwrap().len(), 2);
    assert!(pack.to_string().contains("visible fixture input"));
    let detailed = pack["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["call"]["call_id"] == "detailed")
        .unwrap();
    assert_eq!(detailed["request"]["headers"], json!({}));
    for secret in [
        SYNTHETIC_KEY,
        SYNTHETIC_HEADER,
        "fixture-history-token",
        "fixture-request-secret",
        "fixture-obsolete-auth",
        "fixture-obsolete-custom",
        "fixture-cookie-1",
        "fixture-cookie-2",
        "fixture-query-value",
        "fixture-completed-token",
        "old-user",
        "old-pass",
        "fixture-opaque-blob",
        "fixture-trace-cookie",
        "fixture-historical-proof",
        "fixture-cookie-array",
        "91234567831",
    ] {
        assert!(
            !pack.to_string().contains(secret),
            "diagnostic pack leaked a fixture credential"
        );
    }
    let snapshot = request(&api, Method::GET, "/snapshot", None).await;
    assert_eq!(snapshot["version"], VERSION);
    assert_eq!(snapshot["activity"]["calls_24h"], 2);
    assert_eq!(
        snapshot["activity"]["top_errors_24h"][0]["error_kind"],
        "rate_limit"
    );
    assert_eq!(snapshot["gates"]["external_api"], true);
    assert_eq!(snapshot["providers"][0]["p50_ttft_ms_24h"], 20);
    assert_eq!(snapshot["providers"][0]["p95_ttft_ms_24h"], 40);
    assert_eq!(snapshot["providers"][0]["total_tokens_24h"], 2250);
    for secret in [
        SYNTHETIC_KEY,
        SYNTHETIC_HEADER,
        "fixture-history-token",
        "fixture-local-auth-value",
        "fixture-obsolete-custom",
        "fixture-group-credential",
    ] {
        assert!(
            !snapshot.to_string().contains(secret),
            "snapshot leaked a fixture credential"
        );
    }
    for path in [
        "/llm-calls/missing/flame",
        "/conversations/missing/cost",
        "/conversations/missing/diagnostic-pack",
    ] {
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
