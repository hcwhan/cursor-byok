//! Implements Cursor HTTP endpoints outside the Agent Run stream.
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Extension, State},
    http::{header, request::Parts, HeaderMap, HeaderValue, Request, Response, StatusCode},
    routing::{get, post},
    Router,
};
use tower_http::decompression::RequestDecompressionLayer;

use crate::{
    api::cursor::{
        bidi,
        proxy::{self, CursorProxy},
        run_sse,
    },
    cursor::{
        protocol::{
            connect,
            proto::{agent::v1 as agent, aiserver::v1 as ai},
        },
        services::{
            account, analytics, commit_message, compatibility, entitlement::FreeEntitlementCache,
            knowledge, model_catalog, server_config, tab,
        },
        transport::{TransportParent, TransportRegistry},
    },
    store::OfficialCallWrite,
    Result,
};

#[derive(Clone, Copy)]
struct RouteWaitTimeout(std::time::Duration);

const DEFAULT_ROUTE_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub fn router(
    registry: TransportRegistry,
    clients: crate::network::NetworkClients,
) -> Result<Router> {
    let proxy = CursorProxy::cursor(clients);
    let knowledge = knowledge::KnowledgeService::managed()?;
    Ok(router_with_proxy(registry, proxy, knowledge))
}

fn router_with_proxy(
    registry: TransportRegistry,
    proxy: CursorProxy,
    knowledge_service: knowledge::KnowledgeService,
) -> Router {
    router_with_proxy_timeout(
        registry,
        proxy,
        knowledge_service,
        DEFAULT_ROUTE_WAIT_TIMEOUT,
    )
}

fn router_with_proxy_timeout(
    registry: TransportRegistry,
    proxy: CursorProxy,
    knowledge_service: knowledge::KnowledgeService,
    route_wait_timeout: std::time::Duration,
) -> Router {
    let web_cache = registry.web_cache().router();
    let free_entitlements = FreeEntitlementCache::default();
    Router::new()
        .route("/__byok-api__/healthz", get(health))
        .route("/agent.v1.AgentService/RunSSE", post(run_sse_handler))
        .route("/aiserver.v1.BidiService/BidiAppend", post(bidi_handler))
        .route(
            "/aiserver.v1.AiService/AvailableDocs",
            post(compatibility::available_docs),
        )
        .route(
            "/aiserver.v1.DashboardService/GetEffectiveUserPlugins",
            post(compatibility::effective_user_plugins),
        )
        .route(
            "/aiserver.v1.DashboardService/GetUserPrivacyMode",
            post(compatibility::user_privacy_mode),
        )
        .route(
            "/agent.v1.AgentService/UpdateConversationMetadata",
            post(compatibility::update_conversation_metadata),
        )
        .route(
            "/aiserver.v1.AiService/GetServerConfig",
            post(server_config::get),
        )
        .route(
            "/aiserver.v1.ServerConfigService/GetServerConfig",
            post(server_config::get),
        )
        .route(
            "/aiserver.v1.AiService/AvailableModels",
            post(model_catalog::available_models),
        )
        .route(
            "/agent.v1.AgentService/GetUsableModels",
            post(model_catalog::usable_models),
        )
        .route(
            "/aiserver.v1.AiService/GetUsableModels",
            post(model_catalog::usable_models),
        )
        .route(
            "/aiserver.v1.AiService/WriteGitCommitMessage",
            post(commit_message::write_git_commit_message),
        )
        .route(
            "/aiserver.v1.NetworkService/IsConnected",
            post(is_connected),
        )
        .route(
            "/agent.v1.AgentService/GetDefaultModelForCli",
            post(model_catalog::default_model_for_cli),
        )
        .route(
            "/aiserver.v1.AiService/GetDefaultModelForCli",
            post(model_catalog::default_model_for_cli),
        )
        .route(
            "/aiserver.v1.AiService/GetDefaultModel",
            post(model_catalog::default_model),
        )
        .route(
            "/aiserver.v1.AiService/GetDefaultModelNudgeData",
            post(model_catalog::default_model_nudge),
        )
        .route(
            "/aiserver.v1.AuthService/GetEmail",
            post(account::get_email),
        )
        .route(
            "/aiserver.v1.AuthService/GetUserMeta",
            post(account::get_user_meta),
        )
        .route("/aiserver.v1.DashboardService/GetMe", post(account::get_me))
        .route(
            "/aiserver.v1.DashboardService/GetTeams",
            post(account::get_teams),
        )
        .route(
            "/aiserver.v1.DashboardService/GetUserProfile",
            post(account::get_user_profile),
        )
        .route(
            "/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
            post(account::current_period_usage),
        )
        .route(
            "/aiserver.v1.DashboardService/GetUsageLimitStatusAndActiveGrants",
            post(account::usage_limit_status),
        )
        .route(
            "/aiserver.v1.AiService/KnowledgeBaseAdd",
            post(knowledge::add),
        )
        .route(
            "/aiserver.v1.AiService/KnowledgeBaseList",
            post(knowledge::list),
        )
        .route(
            "/aiserver.v1.AiService/KnowledgeBaseUpdate",
            post(knowledge::update),
        )
        .route(
            "/aiserver.v1.AiService/KnowledgeBaseRemove",
            post(knowledge::remove),
        )
        .route(
            analytics::BOOTSTRAP_STATSIG_PATH,
            post(analytics::bootstrap_statsig),
        )
        .route("/auth/full_stripe_profile", get(account::stripe_profile))
        .route("/auth/stripe_profile", get(account::stripe_profile))
        .route_layer(axum::middleware::from_fn(proxy::guard_buffered_bodies))
        .merge(tab::router())
        .route_layer(DefaultBodyLimit::max(proxy.buffer_limit))
        .route_layer(RequestDecompressionLayer::new())
        .fallback(proxy::forward)
        .method_not_allowed_fallback(proxy::forward)
        .layer(Extension(proxy))
        .layer(Extension(knowledge_service))
        .layer(Extension(free_entitlements))
        .layer(Extension(RouteWaitTimeout(route_wait_timeout)))
        .with_state(registry)
        .merge(web_cache)
}

async fn health() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// `NetworkService/IsConnected` probe. Cursor's always-local extension checks
/// connectivity roughly 10s after any slow request starts; a 404/error here is
/// treated as "network disconnected" and aborts in-flight work (e.g. commit
/// message generation) even while the model is still streaming. Always answer
/// connected with an empty `IsConnectedResponse` so local BYOK generation is
/// never cancelled by this probe.
async fn is_connected() -> Result<Response<Body>> {
    let payload = connect::encode_message(&ai::IsConnectedResponse {})?;
    let mut response = Response::new(Body::from(payload));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/proto"),
    );
    Ok(response)
}

async fn run_sse_handler(
    State(registry): State<TransportRegistry>,
    Extension(proxy): Extension<CursorProxy>,
    Extension(RouteWaitTimeout(route_wait_timeout)): Extension<RouteWaitTimeout>,
    parts: Parts,
    body: Bytes,
) -> Result<Response<Body>> {
    let request: agent::BidiRequestId = connect::decode_unary(&body)?;
    let route =
        match tokio::time::timeout(route_wait_timeout, registry.wait_route(&request.request_id))
            .await
        {
            Ok(route) => route,
            Err(_) => return Err(crate::Error::RunSseWaitTimeout(request.request_id)),
        };
    let trace = registry.trace(&request.request_id);
    trace.resume();
    trace.request(
        "run_sse_request",
        body.clone(),
        serde_json::json!({"request_id": request.request_id}),
    );
    match route {
        crate::cursor::transport::TransportRoute::Local => {
            run_sse::stream(&registry, &request.request_id).await
        }
        crate::cursor::transport::TransportRoute::Upstream(generation) => {
            let response = match proxy::forward(
                Extension(proxy),
                Request::from_parts(parts, Body::from(body)),
            )
            .await
            {
                Ok(response) => response,
                Err(error) => {
                    registry.enqueue_official_call(OfficialCallWrite::Fail {
                        request_id: request.request_id.clone(),
                        attempt: generation as i64,
                        http_status: None,
                        error_message: error.to_string(),
                        at_ms: crate::store::now_ms(),
                    });
                    return Err(error);
                }
            };
            registry
                .mark_upstream_attached(&request.request_id, generation)
                .await;
            Ok(run_sse::upstream(
                registry,
                request.request_id,
                generation,
                response,
                Some(trace),
            )
            .await)
        }
    }
}

async fn bidi_handler(
    State(registry): State<TransportRegistry>,
    Extension(proxy): Extension<CursorProxy>,
    Extension(RouteWaitTimeout(route_wait_timeout)): Extension<RouteWaitTimeout>,
    parts: Parts,
    body: Bytes,
) -> Result<Response<Body>> {
    let request: ai::BidiAppendRequest = connect::decode_unary(&body)?;
    let mut decoded = bidi::decode(&request)?;
    registry.message_modes().fill(&mut decoded.message);
    let first_model = decoded.model_id().map(str::to_owned);
    let conversation_id = decoded.conversation_id().map(str::to_owned);
    let trace = registry.trace(&decoded.request_id);
    let trace_metadata = if trace.is_disabled() {
        serde_json::Value::Null
    } else {
        decoded.trace_metadata()
    };
    let local = if let Some(model_id) = decoded.model_id() {
        if crate::cursor::compile::is_local_config_model_id(model_id) {
            tracing::info!(
                request_id = decoded.request_id,
                model_id,
                "routing Cursor Run to BYOK provider"
            );
            true
        } else {
            tracing::info!(
                request_id = decoded.request_id,
                model_id,
                "routing Cursor Run to Cursor upstream"
            );
            false
        }
    } else if registry.local(&decoded.request_id).await.is_some() {
        true
    } else if registry.upstream(&decoded.request_id).await {
        false
    } else if decoded.seqno > 0 {
        // A tiny follow-up append (such as `ClientHeartbeat` at seqno >= 1) can
        // finish uploading before a large seqno=0 `RunRequest` with screenshots
        // over a remote link; wait for seqno=0 to establish the route instead of
        // aborting the turn with 400. A closed route wakes the waiter so
        // messages for finished runs do not hold the request for the full wait.
        match tokio::time::timeout(
            route_wait_timeout,
            registry.wait_route_or_closed(&decoded.request_id),
        )
        .await
        {
            Ok(crate::cursor::transport::RouteWait::Local) => true,
            Ok(crate::cursor::transport::RouteWait::Upstream(_)) => false,
            Ok(crate::cursor::transport::RouteWait::Closed) => {
                trace.resume();
                if decoded.is_client_heartbeat() {
                    trace.request(
                        "bidi_request",
                        body.clone(),
                        trace_outcome(trace_metadata, true, "closed_heartbeat", None),
                    );
                    return Ok(empty_bidi_response());
                }
                let error = crate::Error::RunNotFound(decoded.request_id.clone());
                trace.request(
                    "bidi_request",
                    body.clone(),
                    trace_outcome(
                        trace_metadata,
                        false,
                        "closed_transport",
                        Some(error.to_string()),
                    ),
                );
                return Err(error);
            }
            Err(_) => {
                trace.resume();
                let error = crate::Error::RouteWaitTimeout {
                    request_id: decoded.request_id.clone(),
                    seqno: decoded.seqno,
                };
                trace.request(
                    "bidi_request",
                    body.clone(),
                    trace_outcome(
                        trace_metadata,
                        false,
                        "route_wait_timeout",
                        Some(error.to_string()),
                    ),
                );
                return Err(error);
            }
        }
    } else {
        trace.resume();
        registry.mark_closed(&decoded.request_id);
        let error = crate::Error::Protocol("first BidiAppend message must select a model".into());
        trace.request(
            "bidi_request",
            body.clone(),
            trace_outcome(
                trace_metadata,
                false,
                "missing_model",
                Some(error.to_string()),
            ),
        );
        return Err(error);
    };
    if first_model.is_some() {
        trace.begin(
            conversation_id.as_deref(),
            if local {
                "local_byok"
            } else {
                "cursor_official"
            },
            first_model.as_deref(),
        );
    } else {
        trace.resume();
    }
    if !local {
        let marked_generation = if first_model.is_some() {
            Some(registry.mark_upstream(&decoded.request_id).await)
        } else {
            None
        };
        if let Some(generation) = marked_generation {
            registry.enqueue_official_call(OfficialCallWrite::Start {
                request_id: decoded.request_id.clone(),
                attempt: generation as i64,
                conversation_id: conversation_id.clone(),
                model_id: first_model.clone(),
                request_bytes: body.len() as i64,
                at_ms: crate::store::now_ms(),
            });
        }
        let traced_body = (!trace.is_disabled()).then(|| body.clone());
        let response = proxy::forward(
            Extension(proxy),
            Request::from_parts(parts, Body::from(body)),
        )
        .await;
        let (accepted, route_outcome, error) = match &response {
            Ok(response) if response.status().is_success() => (true, "upstream", None),
            Ok(response) => (
                false,
                "upstream_rejected",
                Some(format!("upstream returned HTTP {}", response.status())),
            ),
            Err(error) => (false, "upstream_error", Some(error.to_string())),
        };
        if !accepted {
            if let Some(generation) = marked_generation {
                registry
                    .release_upstream(&decoded.request_id, generation)
                    .await;
                registry.enqueue_official_call(OfficialCallWrite::Fail {
                    request_id: decoded.request_id.clone(),
                    attempt: generation as i64,
                    http_status: response
                        .as_ref()
                        .ok()
                        .map(|response| response.status().as_u16()),
                    error_message: error
                        .clone()
                        .unwrap_or_else(|| "upstream request failed".into()),
                    at_ms: crate::store::now_ms(),
                });
            }
        }
        if let Some(body) = traced_body {
            trace.request(
                "bidi_request",
                body,
                trace_outcome(trace_metadata, accepted, route_outcome, error),
            );
        }
        return response;
    }
    let parent = match parent_headers(&parts.headers) {
        Ok(parent) => parent,
        Err(error) => {
            trace.request(
                "bidi_request",
                body,
                trace_outcome(
                    trace_metadata,
                    false,
                    "invalid_parent",
                    Some(error.to_string()),
                ),
            );
            return Err(error);
        }
    };
    let reader = match decoded.message.message.as_ref() {
        Some(agent::agent_client_message::Message::RunRequest(run)) => {
            let max_mode = run
                .requested_model
                .as_ref()
                .map(|model| model.max_mode)
                .or_else(|| run.model_details.as_ref().and_then(|model| model.max_mode))
                .unwrap_or(false);
            crate::cursor::services::describe_image::CursorImageReader::from_session(
                proxy,
                &parts.headers,
                max_mode,
            )
        }
        _ => None,
    };
    match bidi::append(&registry, decoded, parent, reader).await {
        Ok(_) => trace.request(
            "bidi_request",
            body,
            trace_outcome(trace_metadata, true, "local", None),
        ),
        Err(error) => {
            trace.request(
                "bidi_request",
                body,
                trace_outcome(
                    trace_metadata,
                    false,
                    "command_rejected",
                    Some(error.to_string()),
                ),
            );
            return Err(error);
        }
    }
    Ok(empty_bidi_response())
}

fn empty_bidi_response() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/proto"),
    );
    response
}

fn trace_outcome(
    mut metadata: serde_json::Value,
    accepted: bool,
    route_outcome: &str,
    error: Option<String>,
) -> serde_json::Value {
    if let Some(metadata) = metadata.as_object_mut() {
        metadata.insert("accepted".into(), accepted.into());
        metadata.insert("route_outcome".into(), route_outcome.into());
        if let Some(error) = error {
            metadata.insert("error".into(), error.into());
        }
    }
    metadata
}

fn parent_headers(headers: &HeaderMap) -> Result<Option<TransportParent>> {
    let request_id = header_text(headers, "x-parent-request-id")?;
    let tool_call_id = header_text(headers, "x-parent-agent-tool-call-id")?;
    let parent = match (request_id, tool_call_id) {
        (None, None) => None,
        (request_id, tool_call_id) => {
            if request_id.is_none() || tool_call_id.is_none() {
                // Cursor emits these headers independently. A partial link is
                // still the subagent identity, so it must be kept rather than
                // dropping the whole parent link.
                tracing::warn!(
                    parent_request_id = request_id.is_some(),
                    parent_agent_tool_call_id = tool_call_id.is_some(),
                    "Cursor subagent request is missing one of the parent headers"
                );
            }
            Some(TransportParent {
                request_id: request_id.map(str::to_owned),
                tool_call_id: tool_call_id.map(str::to_owned),
            })
        }
    };
    Ok(parent)
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>> {
    headers
        .get(name)
        .map(|value| value.to_str())
        .transpose()
        .map_err(|error| crate::Error::Protocol(format!("invalid {name} header: {error}")))
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use crate::{
        model::ModelInvocation,
        provider::{Provider, ProviderStream},
        store::testing::official_summary,
    };
    use axum::body::to_bytes;
    use prost::Message;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    struct NoProvider;
    impl Provider for NoProvider {
        fn stream(&self, _: ModelInvocation, _: CancellationToken) -> ProviderStream {
            panic!("an unavailable model must not start inference")
        }
    }

    const TEST_BUFFER_LIMIT: usize = 128;

    async fn buffer_test_app(
        upstream: Router,
    ) -> (
        Router,
        CursorProxy,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            temp.path().join("state.db").display()
        ))
        .await
        .unwrap();
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(NoProvider),
            crate::cursor::prompting::PromptCompiler::new(
                crate::cursor::prompting::PromptAssets::embedded().unwrap(),
            ),
        );
        let mut proxy = CursorProxy::testing(
            crate::network::NetworkClients::new(store),
            format!("http://{addr}"),
        );
        proxy.buffer_limit = TEST_BUFFER_LIMIT;
        let app = router_with_proxy(
            registry,
            proxy.clone(),
            knowledge::KnowledgeService::with_root(temp.path().join("rules")).unwrap(),
        );
        (app, proxy, task, temp)
    }

    fn chunked(first: Vec<u8>, last: &'static [u8]) -> Body {
        Body::from_stream(futures_util::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from(first)),
            Ok(Bytes::from_static(last)),
        ]))
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn buffered_routes_reject_excess_decoded_bytes_even_without_content_length() {
        let (app, _, upstream, _temp) = buffer_test_app(Router::new()).await;
        let exact = vec![b'x'; TEST_BUFFER_LIMIT];
        let zipped = gzip(&[b'x'; TEST_BUFFER_LIMIT + 1]);
        assert!(zipped.len() < TEST_BUFFER_LIMIT);
        for path in [
            "/agent.v1.AgentService/RunSSE",
            "/aiserver.v1.BidiService/BidiAppend",
            analytics::BOOTSTRAP_STATSIG_PATH,
            "/aiserver.v1.AiService/KnowledgeBaseList",
        ] {
            for compressed in [false, true] {
                let mut request = Request::post(path);
                let body = if compressed {
                    request = request.header(header::CONTENT_ENCODING, "gzip");
                    chunked(zipped.clone(), b"")
                } else {
                    chunked(exact.clone(), b"x")
                };
                let request = request.body(body).unwrap();
                assert!(!request.headers().contains_key(header::CONTENT_LENGTH));
                assert_eq!(
                    app.clone().oneshot(request).await.unwrap().status(),
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "{path}, gzip={compressed}"
                );
            }
        }
        let request = Request::post("/aiserver.v1.AiService/AvailableDocs")
            .header(
                header::AUTHORIZATION,
                crate::local_app::local_cursor_authorization(),
            )
            .header(header::CONTENT_ENCODING, "gzip")
            .body(chunked(gzip(&exact), b""))
            .unwrap();
        assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::OK);
        upstream.abort();
    }

    #[tokio::test]
    async fn buffered_proxy_accepts_the_exact_limit_and_rejects_either_direction_over_it() {
        let contacted = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new().fallback({
            let contacted = contacted.clone();
            move |request: Request<Body>| {
                let contacted = contacted.clone();
                async move {
                    contacted.fetch_add(1, Ordering::Relaxed);
                    if request.uri().path() == "/exact" {
                        return Response::new(request.into_body());
                    }
                    Response::builder()
                        .header(header::CONTENT_ENCODING, "gzip")
                        .body(chunked(gzip(&[b'x'; TEST_BUFFER_LIMIT + 1]), b""))
                        .unwrap()
                }
            }
        });
        let (app, proxy, upstream, _temp) = buffer_test_app(upstream).await;
        let post = |path: &str, body| Request::post(path).body(body).unwrap();
        let exact = vec![b'x'; TEST_BUFFER_LIMIT];
        let response = proxy::forward_buffered(&proxy, post("/exact", chunked(exact.clone(), b"")))
            .await
            .unwrap();
        assert_eq!(response.body.as_ref(), exact);
        let response = proxy::forward_buffered(&proxy, post("/exact", chunked(exact, b"x")))
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            contacted.load(Ordering::Relaxed),
            1,
            "oversize request must not be forwarded"
        );

        let error = proxy::forward_buffered(&proxy, post("/over", Body::empty()))
            .await
            .err()
            .expect("oversize upstream body must not be returned");
        assert!(
            error.to_string().contains("upstream response exceeds"),
            "{error}"
        );
        let response = app
            .oneshot(post(analytics::BOOTSTRAP_STATSIG_PATH, Body::empty()))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_GATEWAY,
            "a local fallback must not mask a buffer limit violation"
        );
        assert!(
            String::from_utf8_lossy(&to_bytes(response.into_body(), 1024).await.unwrap())
                .contains("upstream response exceeds")
        );
        upstream.abort();
    }

    #[tokio::test]
    async fn passthrough_forwards_before_the_upload_finishes_and_is_not_buffer_limited() {
        use futures_util::StreamExt;
        let read_first = Arc::new(tokio::sync::Notify::new());
        let upstream = Router::new().fallback({
            let read_first = read_first.clone();
            move |request: Request<Body>| {
                let read_first = read_first.clone();
                async move {
                    let mut stream = request.into_body().into_data_stream();
                    let mut size = 0;
                    while let Some(chunk) = stream.next().await {
                        size += chunk.unwrap().len();
                        read_first.notify_one();
                    }
                    size.to_string()
                }
            }
        });
        let (app, _, upstream, _temp) = buffer_test_app(upstream).await;
        let body = Body::from_stream(async_stream::stream! {
            yield Ok::<_, std::io::Error>(Bytes::from_static(b"first"));
            read_first.notified().await;
            yield Ok(Bytes::from(vec![0; TEST_BUFFER_LIMIT]));
        });
        let request = Request::post("/aiserver.v1.AiService/AvailableDocs")
            .body(body)
            .unwrap();
        let response =
            tokio::time::timeout(std::time::Duration::from_secs(3), app.oneshot(request))
                .await
                .expect("upstream must see the first chunk before the second exists")
                .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(response.into_body(), 16).await.unwrap(),
            (5 + TEST_BUFFER_LIMIT).to_string()
        );
        upstream.abort();
    }

    #[tokio::test]
    async fn cursor_rpcs_skip_the_browser_guard() {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            temp.path().join("state.db").display()
        ))
        .await
        .unwrap();
        let clients = crate::network::NetworkClients::new(store.clone());
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(NoProvider),
            crate::cursor::prompting::PromptCompiler::new(
                crate::cursor::prompting::PromptAssets::embedded().unwrap(),
            ),
        );
        let router = router(registry, clients).unwrap();
        // Cursor's own RPCs come from the renderer with a remote Host and skip the browser guard.
        for host in ["127.0.0.1:3001", "untrusted.invalid"] {
            let response = router
                .clone()
                .oneshot(
                    Request::post("/aiserver.v1.NetworkService/IsConnected")
                        .header("host", host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{host}");
        }
    }

    #[tokio::test]
    async fn run_sse_with_a_missing_first_append_has_a_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            temp.path().join("state.db").display()
        ))
        .await
        .unwrap();
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(NoProvider),
            crate::cursor::prompting::PromptCompiler::new(
                crate::cursor::prompting::PromptAssets::embedded().unwrap(),
            ),
        );
        let proxy = CursorProxy::testing(
            crate::network::NetworkClients::new(store),
            "http://127.0.0.1:1".into(),
        );
        let app = router_with_proxy_timeout(
            registry,
            proxy,
            knowledge::KnowledgeService::with_root(temp.path().join("rules")).unwrap(),
            std::time::Duration::from_millis(100),
        );
        let frame = agent::BidiRequestId {
            request_id: "first-append-did-not-arrive".into(),
        };
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            app.oneshot(
                Request::post("/agent.v1.AgentService/RunSSE")
                    .body(Body::from(frame.encode_to_vec()))
                    .unwrap(),
            ),
        )
        .await
        .expect("RunSSE cannot wait forever")
        .unwrap();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("deadline_exceeded"), "{text}");
        assert!(text.contains("first BidiAppend"), "{text}");
        assert!(text.contains("first-append-did-not-arrive"), "{text}");
    }

    #[tokio::test]
    async fn unavailable_byok_models_never_reach_cursor_upstream() {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            temp.path().join("state.db").display()
        ))
        .await
        .unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new().fallback({
            let counter = counter.clone();
            move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::Relaxed);
                    StatusCode::IM_A_TEAPOT
                }
            }
        });
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let upstream_task =
            tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(NoProvider),
            crate::cursor::prompting::PromptCompiler::new(
                crate::cursor::prompting::PromptAssets::embedded().unwrap(),
            ),
        );
        let proxy = CursorProxy::testing(
            crate::network::NetworkClients::new(store),
            format!("http://{addr}"),
        );
        let knowledge = knowledge::KnowledgeService::with_root(temp.path().join("rules")).unwrap();
        let router = router_with_proxy(registry, proxy, knowledge);
        for (idx, model) in [
            "000000abcdeffabc",
            "byok-ff8d2b90-0156-41ec-a2e3-06741280209a",
        ]
        .into_iter()
        .enumerate()
        {
            let request_id = format!("route-{idx}");
            let message = agent::AgentClientMessage {
                message: Some(agent::agent_client_message::Message::RunRequest(
                    agent::AgentRunRequest {
                        requested_model: Some(agent::RequestedModel {
                            model_id: model.into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
            };
            let append = ai::BidiAppendRequest {
                request_id: Some(ai::BidiRequestId {
                    request_id: request_id.clone(),
                }),
                data_binary: message.encode_to_vec(),
                ..Default::default()
            };
            let response = router
                .clone()
                .oneshot(
                    Request::post("/aiserver.v1.BidiService/BidiAppend")
                        .body(Body::from(append.encode_to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{model} must be admitted to local transport"
            );
            let sse = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                router.clone().oneshot(
                    Request::post("/agent.v1.AgentService/RunSSE")
                        .body(Body::from(
                            agent::BidiRequestId { request_id }.encode_to_vec(),
                        ))
                        .unwrap(),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let body = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                to_bytes(sse.into_body(), 16000),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(String::from_utf8_lossy(&body).contains("BYOK model is unavailable"));
        }
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn legacy_plugin_model_requests_are_forwarded_to_cursor_upstream() {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            temp.path().join("state.db").display()
        ))
        .await
        .unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new().fallback({
            let counter = counter.clone();
            move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::Relaxed);
                    StatusCode::IM_A_TEAPOT
                }
            }
        });
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let upstream_task =
            tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(NoProvider),
            crate::cursor::prompting::PromptCompiler::new(
                crate::cursor::prompting::PromptAssets::embedded().unwrap(),
            ),
        );
        let proxy = CursorProxy::testing(
            crate::network::NetworkClients::new(store),
            format!("http://{addr}"),
        );
        let knowledge = knowledge::KnowledgeService::with_root(temp.path().join("rules")).unwrap();
        let router = router_with_proxy(registry, proxy, knowledge);
        let message = agent::AgentClientMessage {
            message: Some(agent::agent_client_message::Message::RunRequest(
                agent::AgentRunRequest {
                    requested_model: Some(agent::RequestedModel {
                        model_id: "plugin:dev.example/codex/gpt-test".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        };
        let append = ai::BidiAppendRequest {
            request_id: Some(ai::BidiRequestId {
                request_id: "legacy-plugin-model".into(),
            }),
            data_binary: message.encode_to_vec(),
            ..Default::default()
        };
        let response = router
            .oneshot(
                Request::post("/aiserver.v1.BidiService/BidiAppend")
                    .body(Body::from(append.encode_to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::IM_A_TEAPOT,
            "legacy plugin model requests must use the Cursor upstream route"
        );
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn out_of_order_client_heartbeat_waits_for_first_run_request_route() {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            temp.path().join("state.db").display()
        ))
        .await
        .unwrap();
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(NoProvider),
            crate::cursor::prompting::PromptCompiler::new(
                crate::cursor::prompting::PromptAssets::embedded().unwrap(),
            ),
        );
        let proxy = CursorProxy::testing(
            crate::network::NetworkClients::new(store),
            "http://127.0.0.1:1".into(),
        );
        let router = router_with_proxy_timeout(
            registry,
            proxy,
            knowledge::KnowledgeService::with_root(temp.path().join("rules")).unwrap(),
            std::time::Duration::from_secs(2),
        );

        let request_id = "out-of-order-req".to_string();
        let heartbeat_msg = agent::AgentClientMessage {
            message: Some(agent::agent_client_message::Message::ClientHeartbeat(
                agent::ClientHeartbeat {},
            )),
        };
        let heartbeat_append = ai::BidiAppendRequest {
            data: String::new(),
            request_id: Some(ai::BidiRequestId {
                request_id: request_id.clone(),
            }),
            append_seqno: 1,
            data_binary: heartbeat_msg.encode_to_vec(),
        };

        let heartbeat_task = tokio::spawn({
            let router = router.clone();
            async move {
                router
                    .oneshot(
                        Request::post("/aiserver.v1.BidiService/BidiAppend")
                            .body(Body::from(heartbeat_append.encode_to_vec()))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let run_msg = agent::AgentClientMessage {
            message: Some(agent::agent_client_message::Message::RunRequest(
                agent::AgentRunRequest {
                    conversation_id: Some("conv-out-of-order".into()),
                    requested_model: Some(agent::RequestedModel {
                        model_id: "byok-missing".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        };
        let run_append = ai::BidiAppendRequest {
            data: String::new(),
            request_id: Some(ai::BidiRequestId {
                request_id: request_id.clone(),
            }),
            append_seqno: 0,
            data_binary: run_msg.encode_to_vec(),
        };
        let run_response = router
            .clone()
            .oneshot(
                Request::post("/aiserver.v1.BidiService/BidiAppend")
                    .body(Body::from(run_append.encode_to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(run_response.status(), StatusCode::OK);

        let heartbeat_response =
            tokio::time::timeout(std::time::Duration::from_secs(2), heartbeat_task)
                .await
                .expect("heartbeat must unblock once seqno=0 arrives")
                .unwrap();
        assert_eq!(heartbeat_response.status(), StatusCode::OK);

        // A seqno=0 append without a model must still fail immediately.
        let bad_first = ai::BidiAppendRequest {
            data: String::new(),
            request_id: Some(ai::BidiRequestId {
                request_id: "missing-model-seq0".into(),
            }),
            append_seqno: 0,
            data_binary: heartbeat_msg.encode_to_vec(),
        };
        let bad_response = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            router.oneshot(
                Request::post("/aiserver.v1.BidiService/BidiAppend")
                    .body(Body::from(bad_first.encode_to_vec()))
                    .unwrap(),
            ),
        )
        .await
        .expect("seqno=0 without model must not wait")
        .unwrap();
        assert_eq!(bad_response.status(), StatusCode::BAD_REQUEST);
    }

    async fn wait_for_route_waiter(registry: &TransportRegistry) {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while registry.route_waiters() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("route waiter must enter the registry wait");
    }

    async fn bidi_routing_app(
        upstream: Router,
        route_wait_timeout: std::time::Duration,
    ) -> (
        Router,
        TransportRegistry,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
    ) {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
        let (app, registry, temp) =
            bidi_routing_app_with_url(format!("http://{addr}"), route_wait_timeout).await;
        (app, registry, task, temp)
    }

    async fn bidi_routing_app_with_url(
        upstream_url: String,
        route_wait_timeout: std::time::Duration,
    ) -> (Router, TransportRegistry, tempfile::TempDir) {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            temp.path().join("state.db").display()
        ))
        .await
        .unwrap();
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(NoProvider),
            crate::cursor::prompting::PromptCompiler::new(
                crate::cursor::prompting::PromptAssets::embedded().unwrap(),
            ),
        );
        let proxy = CursorProxy::testing(crate::network::NetworkClients::new(store), upstream_url);
        let app = router_with_proxy_timeout(
            registry.clone(),
            proxy,
            knowledge::KnowledgeService::with_root(temp.path().join("rules")).unwrap(),
            route_wait_timeout,
        );
        (app, registry, temp)
    }

    fn heartbeat_message() -> agent::AgentClientMessage {
        agent::AgentClientMessage {
            message: Some(agent::agent_client_message::Message::ClientHeartbeat(
                agent::ClientHeartbeat {},
            )),
        }
    }

    fn run_request_message(model: &str) -> agent::AgentClientMessage {
        agent::AgentClientMessage {
            message: Some(agent::agent_client_message::Message::RunRequest(
                agent::AgentRunRequest {
                    conversation_id: Some("conv-routing".into()),
                    requested_model: Some(agent::RequestedModel {
                        model_id: model.into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        }
    }

    fn bidi_append(
        request_id: &str,
        seqno: i64,
        message: agent::AgentClientMessage,
    ) -> ai::BidiAppendRequest {
        ai::BidiAppendRequest {
            data: String::new(),
            request_id: Some(ai::BidiRequestId {
                request_id: request_id.into(),
            }),
            append_seqno: seqno,
            data_binary: message.encode_to_vec(),
        }
    }

    async fn post_bidi(app: &Router, append: &ai::BidiAppendRequest) -> Response<Body> {
        app.clone()
            .oneshot(
                Request::post("/aiserver.v1.BidiService/BidiAppend")
                    .body(Body::from(append.encode_to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn post_run_sse(app: &Router, request_id: &str) -> Response<Body> {
        let body = agent::BidiRequestId {
            request_id: request_id.into(),
        }
        .encode_to_vec();
        app.clone()
            .oneshot(
                Request::post("/agent.v1.AgentService/RunSSE")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    fn upstream_summary_router(chunks: Vec<Bytes>) -> Router {
        Router::new().fallback(move |uri: axum::http::Uri| {
            let chunks = chunks.clone();
            async move {
                if uri.path().ends_with("/RunSSE") {
                    let body = Body::from_stream(futures_util::stream::iter(
                        chunks.into_iter().map(Ok::<_, std::io::Error>),
                    ));
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(body)
                        .unwrap()
                } else {
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::empty())
                        .unwrap()
                }
            }
        })
    }

    #[tokio::test]
    async fn closed_local_run_heartbeat_is_acknowledged_without_waiting() {
        let (app, registry, upstream_task, _temp) = bidi_routing_app(
            Router::new().fallback(|| async { StatusCode::IM_A_TEAPOT }),
            std::time::Duration::from_secs(5),
        )
        .await;
        let request_id = "closed-local-heartbeat";
        let run = post_bidi(
            &app,
            &bidi_append(
                request_id,
                0,
                run_request_message("byok-ff8d2b90-0156-41ec-a2e3-06741280209a"),
            ),
        )
        .await;
        assert_eq!(run.status(), StatusCode::OK);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while registry.local(request_id).await.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "local transport must close after the unavailable model run fails"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let heartbeat = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            post_bidi(&app, &bidi_append(request_id, 1, heartbeat_message())),
        )
        .await
        .expect("heartbeat for a closed local run must not wait for the route timeout");
        assert_eq!(heartbeat.status(), StatusCode::OK);
        assert!(registry.local(request_id).await.is_none());
        upstream_task.abort();
    }

    #[tokio::test]
    async fn closed_upstream_run_heartbeat_is_acknowledged_without_waiting() {
        let forwards = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new().fallback({
            let forwards = forwards.clone();
            move || {
                let forwards = forwards.clone();
                async move {
                    forwards.fetch_add(1, Ordering::Relaxed);
                    StatusCode::OK
                }
            }
        });
        let (app, registry, upstream_task, _temp) =
            bidi_routing_app(upstream, std::time::Duration::from_secs(5)).await;
        let request_id = "closed-upstream-heartbeat";
        let run = post_bidi(
            &app,
            &bidi_append(request_id, 0, run_request_message("claude-4-sonnet")),
        )
        .await;
        assert_eq!(run.status(), StatusCode::OK);
        assert!(registry.upstream(request_id).await);

        let sse = app
            .clone()
            .oneshot(
                Request::post("/agent.v1.AgentService/RunSSE")
                    .body(Body::from(
                        agent::BidiRequestId {
                            request_id: request_id.into(),
                        }
                        .encode_to_vec(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse.status(), StatusCode::OK);
        let _ = to_bytes(sse.into_body(), 1024).await.unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while registry.upstream(request_id).await {
            assert!(
                std::time::Instant::now() < deadline,
                "upstream route must close when the SSE stream finishes"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let forwards_before = forwards.load(Ordering::Relaxed);
        let heartbeat = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            post_bidi(&app, &bidi_append(request_id, 1, heartbeat_message())),
        )
        .await
        .expect("heartbeat for a closed upstream run must not wait for the route timeout");
        assert_eq!(heartbeat.status(), StatusCode::OK);
        assert_eq!(
            forwards.load(Ordering::Relaxed),
            forwards_before,
            "closed upstream heartbeat must not be forwarded"
        );
        upstream_task.abort();
    }

    #[tokio::test]
    async fn rejected_first_append_wakes_a_waiting_heartbeat() {
        let (app, registry, upstream_task, _temp) = bidi_routing_app(
            Router::new().fallback(|| async { StatusCode::OK }),
            std::time::Duration::from_secs(5),
        )
        .await;
        let request_id = "rejected-first-append";
        let waiter = tokio::spawn({
            let app = app.clone();
            let append = bidi_append(request_id, 1, heartbeat_message());
            async move { post_bidi(&app, &append).await }
        });
        wait_for_route_waiter(&registry).await;

        let rejected = post_bidi(&app, &bidi_append(request_id, 0, heartbeat_message())).await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

        let response = tokio::time::timeout(std::time::Duration::from_millis(500), waiter)
            .await
            .expect("waiting heartbeat must wake when seqno=0 is rejected")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn route_wait_timeout_reports_deadline_without_model_wording() {
        let (app, _registry, upstream_task, _temp) = bidi_routing_app(
            Router::new().fallback(|| async { StatusCode::OK }),
            std::time::Duration::from_millis(120),
        )
        .await;
        let response = post_bidi(
            &app,
            &bidi_append("orphan-heartbeat", 1, heartbeat_message()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("deadline_exceeded"), "{text}");
        assert!(text.contains("route wait timed out"), "{text}");
        assert!(!text.contains("select a model"), "{text}");
        upstream_task.abort();
    }

    #[tokio::test]
    async fn closed_route_rejects_non_heartbeat_with_run_not_found() {
        let (app, _registry, upstream_task, _temp) = bidi_routing_app(
            Router::new().fallback(|| async { StatusCode::OK }),
            std::time::Duration::from_secs(5),
        )
        .await;
        let request_id = "closed-non-heartbeat";
        let rejected = post_bidi(&app, &bidi_append(request_id, 0, heartbeat_message())).await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

        let message = agent::AgentClientMessage {
            message: Some(
                agent::agent_client_message::Message::ExecClientControlMessage(Default::default()),
            ),
        };
        let response = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            post_bidi(&app, &bidi_append(request_id, 2, message)),
        )
        .await
        .expect("closed non-heartbeat must not wait for the route timeout");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn new_run_for_the_same_request_id_replaces_a_closed_route() {
        let forwards = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new().fallback({
            let forwards = forwards.clone();
            move || {
                let forwards = forwards.clone();
                async move {
                    forwards.fetch_add(1, Ordering::Relaxed);
                    StatusCode::OK
                }
            }
        });
        let (app, registry, upstream_task, _temp) =
            bidi_routing_app(upstream, std::time::Duration::from_secs(5)).await;
        let request_id = "reused-after-close";
        let rejected = post_bidi(&app, &bidi_append(request_id, 0, heartbeat_message())).await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

        let run = post_bidi(
            &app,
            &bidi_append(request_id, 0, run_request_message("claude-4-sonnet")),
        )
        .await;
        assert_eq!(run.status(), StatusCode::OK);
        assert!(registry.upstream(request_id).await);

        let forwards_before = forwards.load(Ordering::Relaxed);
        let heartbeat = post_bidi(&app, &bidi_append(request_id, 1, heartbeat_message())).await;
        assert_eq!(heartbeat.status(), StatusCode::OK);
        assert_eq!(forwards.load(Ordering::Relaxed), forwards_before + 1);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn reused_request_id_out_of_order_heartbeat_waits_for_new_route() {
        let (app, registry, upstream_task, _temp) = bidi_routing_app(
            Router::new().fallback(|| async { StatusCode::OK }),
            std::time::Duration::from_secs(5),
        )
        .await;
        let request_id = "reused-out-of-order-heartbeat";
        let rejected = post_bidi(&app, &bidi_append(request_id, 0, heartbeat_message())).await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

        let sse_waiter = tokio::spawn({
            let app = app.clone();
            let body = Body::from(
                agent::BidiRequestId {
                    request_id: request_id.into(),
                }
                .encode_to_vec(),
            );
            async move {
                app.oneshot(
                    Request::post("/agent.v1.AgentService/RunSSE")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        });
        wait_for_route_waiter(&registry).await;

        let mut heartbeat = tokio::spawn({
            let app = app.clone();
            let append = bidi_append(request_id, 1, heartbeat_message());
            async move { post_bidi(&app, &append).await }
        });
        let early =
            tokio::time::timeout(std::time::Duration::from_millis(150), &mut heartbeat).await;
        assert!(
            early.is_err(),
            "out-of-order heartbeat for a reused request_id must wait for the new route"
        );

        let run = post_bidi(
            &app,
            &bidi_append(request_id, 0, run_request_message("claude-4-sonnet")),
        )
        .await;
        assert_eq!(run.status(), StatusCode::OK);
        assert!(registry.upstream(request_id).await);

        let heartbeat_response = tokio::time::timeout(std::time::Duration::from_secs(1), heartbeat)
            .await
            .expect("heartbeat must unblock once the new route arrives")
            .unwrap();
        assert_eq!(heartbeat_response.status(), StatusCode::OK);

        let sse = tokio::time::timeout(std::time::Duration::from_secs(1), sse_waiter)
            .await
            .expect("RunSSE must attach to the new route")
            .unwrap();
        assert_eq!(sse.status(), StatusCode::OK);
        let _ = to_bytes(sse.into_body(), 1024).await.unwrap();
        upstream_task.abort();
    }

    #[tokio::test]
    async fn run_sse_keeps_waiting_through_a_closed_route_until_the_new_route_arrives() {
        let (app, registry, upstream_task, _temp) = bidi_routing_app(
            Router::new().fallback(|| async { StatusCode::OK }),
            std::time::Duration::from_secs(5),
        )
        .await;
        let request_id = "resumed-after-close";
        let rejected = post_bidi(&app, &bidi_append(request_id, 0, heartbeat_message())).await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

        let sse_waiter = tokio::spawn({
            let app = app.clone();
            let body = Body::from(
                agent::BidiRequestId {
                    request_id: request_id.into(),
                }
                .encode_to_vec(),
            );
            async move {
                app.oneshot(
                    Request::post("/agent.v1.AgentService/RunSSE")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        });
        wait_for_route_waiter(&registry).await;

        let run = post_bidi(
            &app,
            &bidi_append(request_id, 0, run_request_message("claude-4-sonnet")),
        )
        .await;
        assert_eq!(run.status(), StatusCode::OK);

        let sse = tokio::time::timeout(std::time::Duration::from_secs(1), sse_waiter)
            .await
            .expect("RunSSE must keep waiting through a closed route until the new route arrives")
            .unwrap();
        assert_eq!(sse.status(), StatusCode::OK);
        let _ = to_bytes(sse.into_body(), 1024).await.unwrap();
        upstream_task.abort();
    }

    #[tokio::test]
    async fn failed_first_upstream_append_releases_route() {
        let (app, registry, _temp) = bidi_routing_app_with_url(
            "http://127.0.0.1:1".into(),
            std::time::Duration::from_secs(5),
        )
        .await;
        let request_id = "failed-upstream-forward";
        let response = post_bidi(
            &app,
            &bidi_append(request_id, 0, run_request_message("claude-4-sonnet")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(!registry.upstream(request_id).await);
        registry.flush_official_calls().await;
        let row = official_summary(registry.store(), request_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(row.http_status, None);
        assert!(row.request_bytes > 0);
        assert!(!row.error_message.unwrap().is_empty());

        let heartbeat = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            post_bidi(&app, &bidi_append(request_id, 1, heartbeat_message())),
        )
        .await
        .expect("heartbeat for a released route must not wait for the route timeout");
        assert_eq!(heartbeat.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rejected_first_upstream_append_releases_route() {
        let upstream = Router::new().fallback(|| async { StatusCode::INTERNAL_SERVER_ERROR });
        let (app, registry, upstream_task, _temp) =
            bidi_routing_app(upstream, std::time::Duration::from_secs(5)).await;
        let request_id = "rejected-upstream-forward";
        let response = post_bidi(
            &app,
            &bidi_append(request_id, 0, run_request_message("claude-4-sonnet")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!registry.upstream(request_id).await);
        registry.flush_official_calls().await;
        let row = official_summary(registry.store(), request_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(row.http_status, Some(500));
        assert!(row
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("500")));

        let message = agent::AgentClientMessage {
            message: Some(
                agent::agent_client_message::Message::ExecClientControlMessage(Default::default()),
            ),
        };
        let response = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            post_bidi(&app, &bidi_append(request_id, 2, message)),
        )
        .await
        .expect("closed route must not wait for the route timeout");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn stale_upstream_release_keeps_newer_generation() {
        let (_app, registry, _temp) = bidi_routing_app_with_url(
            "http://127.0.0.1:1".into(),
            std::time::Duration::from_secs(5),
        )
        .await;
        let request_id = "stale-upstream-release";
        let first = registry.mark_upstream(request_id).await;
        let second = registry.mark_upstream(request_id).await;
        assert!(second > first);

        assert!(!registry.release_upstream(request_id, first).await);
        assert!(registry.upstream(request_id).await);

        assert!(registry.release_upstream(request_id, second).await);
        assert!(!registry.upstream(request_id).await);
    }

    #[tokio::test]
    async fn dropping_upstream_sse_before_poll_releases_route() {
        let (_app, registry, _temp) = bidi_routing_app_with_url(
            "http://127.0.0.1:1".into(),
            std::time::Duration::from_secs(5),
        )
        .await;
        let request_id = "unpolled-upstream-sse";
        let generation = registry.mark_upstream(request_id).await;
        let response = run_sse::upstream(
            registry.clone(),
            request_id.into(),
            generation,
            Response::new(Body::empty()),
            None,
        )
        .await;
        drop(response);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while registry.upstream(request_id).await {
            assert!(
                std::time::Instant::now() < deadline,
                "dropping an unpolled upstream SSE response must release the route"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn upstream_bidi_and_run_sse_record_a_completed_summary() {
        let request_id = "official-completed-summary";
        let frame = connect::encode_end_stream();
        let (app, registry, upstream_task, _temp) = bidi_routing_app(
            upstream_summary_router(vec![frame.clone()]),
            std::time::Duration::from_secs(5),
        )
        .await;
        let append = bidi_append(request_id, 0, run_request_message("claude-4-sonnet"));
        let request_bytes = append.encode_to_vec().len() as i64;
        let bidi = post_bidi(&app, &append).await;
        assert_eq!(bidi.status(), StatusCode::OK);
        let sse = post_run_sse(&app, request_id).await;
        assert_eq!(sse.status(), StatusCode::OK);
        let _ = to_bytes(sse.into_body(), 1024).await.unwrap();
        registry.flush_official_calls().await;
        let row = official_summary(registry.store(), request_id).await;
        assert_eq!(row.status, "completed");
        assert_eq!(row.http_status, Some(200));
        assert_eq!(row.conversation_id.as_deref(), Some("conv-routing"));
        assert_eq!(row.model_id.as_deref(), Some("claude-4-sonnet"));
        assert_eq!(row.request_bytes, request_bytes);
        assert_eq!(row.response_bytes, frame.len() as i64);
        assert_eq!(row.response_event_count, 1);
        assert_eq!(row.error_message, None);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn unreachable_runsse_upstream_records_failed_summary_without_http_status() {
        let request_id = "official-runsse-forward-failure";
        let (app, registry, _temp) = bidi_routing_app_with_url(
            "http://127.0.0.1:1".into(),
            std::time::Duration::from_secs(5),
        )
        .await;
        let generation = registry.mark_upstream(request_id).await;
        registry
            .store()
            .start_official_call_at(
                request_id,
                generation as i64,
                Some("conv-runsse-failure"),
                Some("model-official"),
                0,
                crate::store::now_ms(),
            )
            .await
            .unwrap();
        let sse = post_run_sse(&app, request_id).await;
        assert_eq!(sse.status(), StatusCode::BAD_GATEWAY);
        registry.flush_official_calls().await;
        let row = official_summary(registry.store(), request_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(row.http_status, None);
        assert_eq!(row.attempt_id, generation as i64);
        assert_eq!(row.response_bytes, 0);
        assert_eq!(row.response_event_count, 0);
        assert!(row
            .error_message
            .as_deref()
            .is_some_and(|message| !message.is_empty()));
    }

    #[tokio::test]
    async fn split_connect_error_terminal_marks_summary_as_error() {
        let request_id = "official-connect-error-summary";
        let frame = connect::encode_error_end_stream(&connect::ConnectStreamError {
            code: connect::ConnectCode::Unavailable,
            message: "stream failed".into(),
            details: Vec::new(),
        })
        .unwrap();
        let first = frame.slice(..3);
        let second = frame.slice(3..);
        let (app, registry, upstream_task, _temp) = bidi_routing_app(
            upstream_summary_router(vec![first.clone(), second.clone()]),
            std::time::Duration::from_secs(5),
        )
        .await;
        let bidi = post_bidi(
            &app,
            &bidi_append(request_id, 0, run_request_message("claude-4-sonnet")),
        )
        .await;
        assert_eq!(bidi.status(), StatusCode::OK);
        let sse = post_run_sse(&app, request_id).await;
        assert_eq!(sse.status(), StatusCode::OK);
        let _ = to_bytes(sse.into_body(), 1024).await.unwrap();
        registry.flush_official_calls().await;
        let row = official_summary(registry.store(), request_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(row.http_status, Some(200));
        assert_eq!(
            row.error_message.as_deref(),
            Some("unavailable: stream failed")
        );
        assert_eq!(row.response_bytes, frame.len() as i64);
        assert_eq!(row.response_event_count, 2);
        upstream_task.abort();
    }
}
