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
    model::{ModelConfigInput, ModelType, OPENAI_CHAT_ENDPOINT},
    network::NetworkClients,
    plugin::{PluginRegistry, PluginRuntime},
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

async fn setup() -> (Router, Store, tempfile::TempDir) {
    let (directory, store) = fixtures::temp_store().await;
    store.create_model(&model_input()).await.unwrap();
    let runtime = PluginRuntime::managed().unwrap();
    let plugins = PluginRegistry::managed(store.clone(), runtime.clone(), "0.1.0".into()).unwrap();
    let control = ControlService::new(
        store.clone(),
        Arc::new(fake_provider::FakeProvider::default()),
        runtime,
        plugins,
        NetworkClients::new(store.clone()),
        fixtures::remote(&store),
        "0.1.0".into(),
    )
    .unwrap();
    let router = control::api_router(control);
    (router, store, directory)
}

/// Chrome marks an extension's own requests `none`, which no other management
/// request may carry; the token alone decides about these.
#[tokio::test]
async fn the_browser_extension_is_let_in_by_its_token_and_nowhere_else() {
    let (router, _, _directory) = setup().await;
    let status = |path: &str| {
        let request = Request::get(format!("/__byok-api__/api{path}"))
            .header(header::HOST, "127.0.0.1:3010")
            .header("sec-fetch-site", "none")
            .body(Body::empty())
            .unwrap();
        let router = router.clone();
        async move { router.oneshot(request).await.unwrap().status() }
    };
    let next = status("/browser-devtools/next?browser=one").await;
    assert_eq!(next, StatusCode::UNAUTHORIZED);
    assert_eq!(status("/browser-devtools").await, StatusCode::FORBIDDEN);
    assert_eq!(status("/models").await, StatusCode::FORBIDDEN);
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

#[tokio::test]
async fn minimal_mode_defaults_off_and_survives_reopening_the_database() {
    let (router, store, directory) = setup().await;
    let path = "/__byok-api__/api/settings/minimal-mode";
    for (method, request, expected) in [
        ("GET", json!({}), false),
        ("PUT", json!({"enabled": true}), true),
        ("GET", json!({}), true),
        ("PUT", json!({"enabled": false}), false),
        ("GET", json!({}), false),
        ("PUT", json!({"enabled": true}), true),
    ] {
        let (status, body) = send(router.clone(), method, path, request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"enabled": expected})
        );
    }
    drop(router);
    store.pool().close().await;
    let reopened = Store::connect(&format!(
        "sqlite://{}",
        directory.path().join("test.db").display()
    ))
    .await
    .unwrap();
    assert!(reopened.minimal_mode_enabled().await.unwrap());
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
