//! Guards retained control API authentication, credentials, persistence, and routing behavior.
#[path = "support/fake_provider.rs"]
mod fake_provider;
#[path = "support/fixtures.rs"]
mod fixtures;

use std::sync::Arc;

use axum::{
    body::{to_bytes, Body},
    http::{header, HeaderMap, Request, StatusCode},
    Json, Router,
};
use cursor_server::{
    control::{self, ControlService},
    model::{ModelConfigInput, ModelType, NewLlmCall, ProviderType, OPENAI_CHAT_ENDPOINT},
    network::NetworkClients,
    store::Store,
};
use serde_json::{json, Value};
use tower::ServiceExt;

fn model_input() -> ModelConfigInput {
    ModelConfigInput {
        supports_images: true,
        sort_order: 0,
        display_name: "Example".into(),
        group_name: Some("work".into()),
        model_type: ModelType::OpenAi,
        base_url: "https://example.com/v1".into(),
        use_full_url: false,
        api_key: "upstream".into(),
        tooltip_data: "test".into(),
        model_id: "qwen/model".into(),
        reasoning_effort: None,
        openai_endpoint: OPENAI_CHAT_ENDPOINT.into(),
        openai_extra_params_enabled: false,
        openai_extra_params: json!({}),
        custom_headers_enabled: false,
        custom_headers: json!({}),
        anthropic_extra_params_enabled: false,
        anthropic_extra_params: json!({}),
        context_window_tokens: None,
        max_completion_tokens: None,
        anthropic_max_tokens: None,
        anthropic_thinking_effort: None,
        thinking_budget_tokens: None,
    }
}

async fn setup() -> (Router, Store, cursor_server::store::testing::TempDbDir) {
    let (directory, store) = fixtures::temp_store().await;
    store.create_model(&model_input()).await.unwrap();
    let control = ControlService::new(
        store.clone(),
        Arc::new(fake_provider::FakeProvider::default()),
        NetworkClients::new(store.clone()),
        "0.1.0".into(),
    )
    .unwrap();
    let router = control::api_router(control);
    (router, store, directory)
}

#[tokio::test]
async fn management_model_responses_do_not_echo_saved_credentials() {
    let (router, store, _directory) = setup().await;
    let model = store.models().await.unwrap().remove(0);
    let path = format!("/__byok-api__/api/models/{}", model.model_hash);
    let mut input = model_input();
    input.custom_headers_enabled = true;
    input.custom_headers = json!({"X-Api-Token":"header-secret"});
    let (status, body) = send(
        router.clone(),
        "PUT",
        &path,
        serde_json::to_value(&input).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let assert_redacted = |bytes: &[u8]| {
        let value: Value = serde_json::from_slice(bytes).unwrap();
        let model = if value.is_array() { &value[0] } else { &value };
        assert!(model.get("api_key").is_none());
        assert!(model.get("custom_headers").is_none());
    };
    assert_redacted(body.as_bytes());
    let (status, body) = send(router.clone(), "GET", "/__byok-api__/api/models", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_redacted(body.as_bytes());
    let mut edited = serde_json::to_value(&input).unwrap();
    edited["display_name"] = "Renamed".into();
    edited.as_object_mut().unwrap().remove("api_key");
    edited["custom_headers"] = Value::Null;
    assert_eq!(
        send(router.clone(), "PUT", &path, edited.clone()).await.0,
        StatusCode::OK
    );
    let updated = store.model(&model.model_hash).await.unwrap().unwrap();
    assert_eq!(updated.api_key, "upstream");
    assert_eq!(updated.custom_headers, input.custom_headers);
    edited["base_url"] = "https://other.example/v1".into();
    assert_eq!(
        send(router, "PUT", &path, edited).await.0,
        StatusCode::BAD_REQUEST
    );
}

async fn send(router: Router, method: &str, path: &str, body: Value) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    let response = router
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn model_discovery_reuses_saved_credentials_only_for_the_same_origin() {
    let (app, store, _directory) = setup().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().route(
        "/v1/models",
        axum::routing::get(move |headers: HeaderMap| {
            sender.send(headers).unwrap();
            async { Json(json!({"data":[{"id":"listed-model"}]})) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let mut input = model_input();
    input.base_url = format!("http://127.0.0.1:{port}");
    input.custom_headers_enabled = true;
    input.custom_headers = json!({"x-provider-token":"saved-header"});
    let model = store.create_model(&input).await.unwrap();
    let discover = |url: String| {
        send(
            app.clone(),
            "POST",
            "/__byok-api__/api/models/discover",
            json!({"type":"openai", "model_hash": model.model_hash, "base_url": url,
                "api_key":"", "custom_headers_enabled":true, "custom_headers":null}),
        )
    };
    let (status, body) = discover(input.base_url).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["models"],
        json!(["listed-model"])
    );
    let headers = requests.try_recv().unwrap();
    assert_eq!(headers[header::AUTHORIZATION], "Bearer upstream");
    assert_eq!(headers["x-provider-token"], "saved-header");
    let (status, _) = discover(format!("http://localhost:{port}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(requests.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn the_control_api_never_serves_promotions_or_contacts_the_ad_service() {
    let (router, _, _directory) = setup().await;

    let promotions = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/__byok-api__/api/promotions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(promotions.status(), StatusCode::NOT_FOUND);

    let image = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/__byok-api__/api/promotions/images/00.png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(image.status(), StatusCode::NOT_FOUND);

    let dismissal = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/__byok-api__/api/promotions/any-ad/dismissals")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"reason":"no ads"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dismissal.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn provider_preset_routes_are_not_served_by_the_control_api() {
    let (router, _, _directory) = setup().await;
    for (method, path) in [
        ("GET", "/__byok-api__/api/provider/presets"),
        ("POST", "/__byok-api__/api/provider/presets"),
        ("PUT", "/__byok-api__/api/provider/presets/preset-id"),
        ("DELETE", "/__byok-api__/api/provider/presets/preset-id"),
        (
            "POST",
            "/__byok-api__/api/provider/presets/preset-id/activate",
        ),
    ] {
        let (status, body) = send(router.clone(), method, path, json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
    }
}

#[tokio::test]
async fn the_operational_snapshot_no_longer_reports_presets() {
    let (router, _, _directory) = setup().await;
    let (status, body) = send(router, "GET", "/__byok-api__/api/snapshot", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snapshot: Value = serde_json::from_str(&body).unwrap();
    assert!(
        snapshot.get("presets").is_none(),
        "snapshot still reports retired presets: {body}"
    );
    let mut keys: Vec<&str> = snapshot
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "activity",
            "generated_at_ms",
            "providers",
            "service",
            "version"
        ],
        "snapshot reports retired or unexpected top-level fields: {body}"
    );
    assert_eq!(snapshot["providers"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn detailed_logging_routes_are_not_registered() {
    let (router, _, _directory) = setup().await;
    for (method, path) in [
        ("GET", "/__byok-api__/api/settings/observability"),
        ("PUT", "/__byok-api__/api/settings/observability"),
        ("GET", "/__byok-api__/api/llm-calls/call-id"),
        ("GET", "/__byok-api__/api/llm-calls/call-id/diagnostic"),
        ("GET", "/__byok-api__/api/conversations/id/diagnostic-pack"),
    ] {
        let (status, body) = send(router.clone(), method, path, json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
    }
}

#[tokio::test]
async fn clearing_statistics_requires_an_explicit_all_scope() {
    let (router, store, _directory) = setup().await;
    store
        .start_llm_call(&NewLlmCall {
            call_id: "kept-until-confirmed".into(),
            run_id: "run".into(),
            conversation_id: "conversation".into(),
            provider_call_index: 0,
            model_hash: String::new(),
            provider_type: ProviderType::OpenAiChat,
            provider_url: "https://example.com".into(),
            request_type: ProviderType::OpenAiChat,
            request_url: "https://example.com/v1/chat/completions".into(),
            model_id: "model".into(),
            display_name: "Model".into(),
            reasoning_effort: None,
            fast: false,
            message_count: 0,
            tool_count: 0,
        })
        .await
        .unwrap();
    let path = "/__byok-api__/api/settings/storage/statistics";
    for body in [json!({"scope":"details"}), json!({})] {
        let (status, response) = send(router.clone(), "DELETE", path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    }
    let response = router
        .clone()
        .oneshot(Request::delete(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(store.statistics_storage().await.unwrap().call_count, 1);

    let (status, body) = send(router, "DELETE", path, json!({"scope":"all"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["call_count"],
        0
    );
    assert_eq!(store.statistics_storage().await.unwrap().call_count, 0);
}
