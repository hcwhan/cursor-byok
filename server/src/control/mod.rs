//! Exposes the local control API.
mod acp;
mod browser_devtools;
mod calls;
mod diagnostics;
mod faults;
mod harness;
mod magpie;
mod migration;
mod model_prices;
mod models;
mod overview;
mod pi;
mod plugins;
mod presets;
mod remote;
mod service;
mod settings;
mod snapshot;
#[cfg(test)]
mod test_support;

use axum::{
    body::{to_bytes, Body},
    extract::{Request as AxumRequest, State},
    http::{header, HeaderMap, Request, Response, StatusCode},
    middleware::{self, Next},
    response::IntoResponse,
    routing::{any, get, post, put},
    Router,
};
use tower_http::services::ServeDir;
use url::Url;

#[derive(Clone, Copy)]
pub(crate) struct InferenceAddress(pub std::net::SocketAddr);

impl InferenceAddress {
    fn local_client_url(self) -> String {
        let mut address = self.0;
        match address.ip() {
            std::net::IpAddr::V4(ip) if ip.is_unspecified() => {
                address.set_ip(std::net::Ipv4Addr::LOCALHOST.into())
            }
            std::net::IpAddr::V6(ip) if ip.is_unspecified() => {
                address.set_ip(std::net::Ipv6Addr::LOCALHOST.into())
            }
            _ => {}
        }
        format!("http://{address}/byok/v1")
    }
}

pub use service::{
    CallDetail, CallSummary, ControlService, DiscoveredModels, LegacyModelImportPreview,
    LegacyModelImportResult, ModelConnectivityResult, ModelDiscoveryInput, ObservabilitySettings,
};

pub fn web_router(service: ControlService, assets: impl AsRef<std::path::Path>) -> Router {
    Router::new()
        .nest_service(
            "/__byok-api__",
            ServeDir::new(assets).append_index_html_on_directories(true),
        )
        .merge(api_router(service))
}

pub fn proxy_web_router(service: ControlService, target: Url) -> Router {
    frontend_proxy_router(target).merge(api_router(service))
}

fn frontend_proxy_router(target: Url) -> Router {
    let state = FrontendProxy {
        client: reqwest::Client::new(),
        target: target.as_str().trim_end_matches('/').to_string(),
    };
    Router::new()
        .route("/__byok-api__/", any(proxy_frontend))
        .route("/__byok-api__/{*path}", any(proxy_frontend))
        .with_state(state)
}

#[derive(Clone)]
struct FrontendProxy {
    client: reqwest::Client,
    target: String,
}

async fn proxy_frontend(
    State(proxy): State<FrontendProxy>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/__byok-api__/");
    let mut upstream = proxy
        .client
        .request(parts.method, format!("{}{path}", proxy.target));
    for (name, value) in &parts.headers {
        if name != header::HOST && name != header::CONNECTION {
            upstream = upstream.header(name, value);
        }
    }
    let body = match to_bytes(body, 64 * 1024 * 1024).await {
        Ok(body) => body,
        Err(error) => return proxy_error(error),
    };
    let upstream = match upstream.body(body).send().await {
        Ok(response) => response,
        Err(error) => return proxy_error(error),
    };
    let status = upstream.status();
    let headers = upstream.headers().clone();
    let body = match upstream.bytes().await {
        Ok(body) => body,
        Err(error) => return proxy_error(error),
    };
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    for (name, value) in &headers {
        if name != header::CONNECTION
            && name != header::TRANSFER_ENCODING
            && name != header::CONTENT_LENGTH
        {
            response.headers_mut().insert(name, value.clone());
        }
    }
    response
}

fn proxy_error(error: impl std::fmt::Display) -> Response<Body> {
    tracing::warn!(%error, "frontend development proxy failed");
    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .body(Body::from("frontend development server is unavailable"))
        .expect("static proxy error response")
}

pub fn api_router(service: ControlService) -> Router {
    Router::new()
        .route(
            "/__byok-api__/api/models",
            get(models::list).post(models::create),
        )
        .route("/__byok-api__/api/providers/magpie",get(magpie::status).post(magpie::connect).delete(magpie::disconnect))
        .route("/__byok-api__/api/providers/magpie/selection",put(magpie::select))
        .route("/__byok-api__/api/providers/magpie/customize",put(magpie::customize))
        .route("/__byok-api__/api/providers/acp",get(acp::status).post(acp::connect).delete(acp::disconnect))
        .route("/__byok-api__/api/providers/acp/selection",put(acp::select))
        .route("/__byok-api__/api/providers/acp/customize",put(acp::customize))
        .route("/__byok-api__/api/providers/pi",get(pi::status).post(pi::connect).delete(pi::disconnect))
        .route("/__byok-api__/api/providers/pi/install",post(pi::install).delete(pi::cancel_install))
        .route("/__byok-api__/api/providers/pi/login",post(pi::start_login).delete(pi::cancel_login))
        .route("/__byok-api__/api/providers/pi/login/callback",post(pi::submit_login_callback))
        .route("/__byok-api__/api/providers/pi/logout",post(pi::logout))
        .route("/__byok-api__/api/providers/pi/selection",put(pi::select))
        .route("/__byok-api__/api/providers/pi/customize",put(pi::customize))
        .route("/__byok-api__/api/settings/vision", get(settings::get_vision).put(settings::update_vision))
        .route("/__byok-api__/api/settings/semantic-search", get(settings::get_semantic_search).put(settings::update_semantic_search))
        .route("/__byok-api__/api/settings/cache-warmup", get(settings::get_cache_warmup).put(settings::update_cache_warmup))
        .route("/__byok-api__/api/settings/minimal-mode", get(settings::get_minimal_mode).put(settings::update_minimal_mode))
        .route("/__byok-api__/api/settings/local-run", get(settings::get_local_run).put(settings::update_local_run))
        .route("/__byok-api__/api/harness/cursor/ssh-agent", post(harness::prepare_ssh_agent))
        .route("/__byok-api__/api/models/discover", post(models::discover))
        .route(
            "/__byok-api__/api/models/import-v0049",
            get(models::preview_v0049).post(models::import_v0049),
        )
        .route("/__byok-api__/api/models/order", put(models::reorder))
        .route("/__byok-api__/api/overview", get(overview::get))
        .route("/__byok-api__/api/snapshot", get(snapshot::get))
        .route("/__byok-api__/api/provider/faults", get(faults::list).put(faults::update))
        .route("/__byok-api__/api/provider/faults/{model_hash}", axum::routing::delete(faults::remove))
        .route("/__byok-api__/api/provider/faults/clear", post(faults::clear))
        .route("/__byok-api__/api/provider/presets", get(presets::list).post(presets::create))
        .route("/__byok-api__/api/provider/presets/{id}", put(presets::update).delete(presets::remove))
        .route("/__byok-api__/api/provider/presets/{id}/activate", post(presets::activate))
        .route("/__byok-api__/api/llm-calls/{call_id}/flame", get(diagnostics::flame))
        .route("/__byok-api__/api/conversations/{conversation_id}/cost", get(diagnostics::cost))
        .route("/__byok-api__/api/conversations/{conversation_id}/diagnostic-pack", get(diagnostics::diagnostic_pack))
        .route(
            "/__byok-api__/api/models/{model_hash}",
            put(models::update).delete(models::remove),
        )
        .route(
            "/__byok-api__/api/models/{model_hash}/test/{test_id}",
            post(models::test).delete(models::cancel),
        )
        .route("/__byok-api__/api/llm-calls", get(calls::list))
        .route("/__byok-api__/api/llm-calls/summary", get(calls::summary))
        .route("/__byok-api__/api/browser-devtools", get(browser_devtools::status))
        .route("/__byok-api__/api/llm-calls/{call_id}", get(calls::detail))
        .route("/__byok-api__/api/llm-calls/{call_id}/diagnostic", get(calls::diagnostic))
        .route("/__byok-api__/api/plugins", get(plugins::list))
        .route(
            "/__byok-api__/api/plugins/runtime",
            get(plugins::runtime_status)
                .post(plugins::initialize_runtime)
                .delete(plugins::cancel_runtime_initialization),
        )
        .route(
            "/__byok-api__/api/plugins/oauth/{session_id}/poll",
            post(plugins::oauth_poll),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}",
            axum::routing::delete(plugins::remove),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}/resources/{resource_type}/add/{method_id}/begin",
            post(plugins::oauth_begin),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}/resources/{resource_type}/import",
            post(plugins::import),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}/resources/{resource_type}/export",
            get(plugins::export_resources),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}/resources/{resource_type}/{resource_id}",
            axum::routing::delete(plugins::delete_resource),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}/resources/{resource_type}/{resource_id}/actions/{action_id}",
            post(plugins::action),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}/resources/{resource_type}/{resource_id}/refresh",
            post(plugins::refresh_resource),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}/providers/{provider_id}/models/sync",
            post(plugins::sync_models),
        )
        .route(
            "/__byok-api__/api/plugins/{plugin_id}/providers/{provider_id}/models/enabled",
            put(plugins::set_model_enabled),
        )
        .route("/__byok-api__/api/migration/export", get(migration::export))
        .route("/__byok-api__/api/migration/import", post(migration::import))
        .route(
            "/__byok-api__/api/settings/observability",
            get(settings::get).put(settings::update),
        )
        .route(
            "/__byok-api__/api/settings/ports",
            get(settings::get_ports).put(settings::update_ports),
        )
        .route(
            "/__byok-api__/api/settings/external-api",
            get(settings::get_external_api).put(settings::update_external_api),
        )
        .route(
            "/__byok-api__/api/settings/storage/statistics",
            get(settings::get_storage).delete(settings::clear_storage),
        )
        .route(
            "/__byok-api__/api/settings/storage/compact",
            post(settings::compact_storage),
        )
        .route(
            "/__byok-api__/api/settings/storage/retention",
            get(settings::get_retention).put(settings::update_retention),
        )
        .route(
            "/__byok-api__/api/settings/proxy",
            get(settings::get_proxy).put(settings::update_proxy),
        )
        .route(
            "/__byok-api__/api/settings/tab",
            get(settings::get_tab).put(settings::update_tab),
        )
        .route(
            "/__byok-api__/api/settings/desktop",
            get(settings::get_desktop).put(settings::update_desktop),
        )
        .route(
            "/__byok-api__/api/settings/desktop/language",
            axum::routing::put(settings::update_desktop_language),
        )
        .route(
            "/__byok-api__/api/settings/commit",
            get(settings::get_commit).put(settings::update_commit),
        )
        .route(
            "/__byok-api__/api/model-prices",
            get(model_prices::list)
                .put(model_prices::upsert)
                .delete(model_prices::clear),
        )
        .route(
            "/__byok-api__/api/remote",
            get(remote::status).put(remote::set_enabled),
        )
        .route(
            "/__byok-api__/api/remote/relay",
            axum::routing::put(remote::set_relay),
        )
        .route("/__byok-api__/api/remote/pairing", post(remote::pair))
        .route(
            "/__byok-api__/api/remote/devices/{id}",
            axum::routing::delete(remote::remove_device),
        )
        .route(
            "/__byok-api__/api/harness/cursor/status",
            get(harness::status),
        )
        .route(
            "/__byok-api__/api/harness/cursor/ca/initialize",
            post(harness::initialize_ca),
        )
        .route(
            "/__byok-api__/api/harness/cursor/enabled",
            put(harness::set_enabled),
        )
        .route(
            "/__byok-api__/api/harness/cursor/daemon-guard",
            put(harness::set_daemon_guard),
        )
        .route(
            "/__byok-api__/api/harness/cursor/stale-daemon/stop",
            post(harness::stop_stale_daemon),
        )
        .route(
            "/__byok-api__/api/harness/cursor/stale-daemon/dismiss",
            post(harness::dismiss_stale_daemon),
        )
        .route(
            "/__byok-api__/api/harness/cursor/workspace-extension/status",
            get(harness::workspace_extension_status),
        )
        .route(
            "/__byok-api__/api/harness/cursor/workspace-extension/install",
            post(harness::install_workspace_extension),
        )
        .route(
            "/__byok-api__/api/harness/cursor/workspace-extension/vsix",
            post(harness::save_workspace_extension_vsix),
        )
        .layer(middleware::from_fn(same_origin))
        .merge(browser_devtools::extension_router())
        .with_state(service)
}

/// The page origin Cursor's renderer uses for its RPCs. Browsers set Origin themselves, so a page cannot fake it.
const CURSOR_RENDERER_ORIGIN: &str = "vscode-file://vscode-app";

/// Loopback alone does not isolate the API from browser requests or DNS rebinding.
pub(crate) async fn same_origin(request: AxumRequest, next: Next) -> Response<Body> {
    let headers = request.headers();
    // The renderer runs on the local file protocol, not a browser page; downstream handlers validate these RPCs.
    if cursor_renderer_origin(headers) {
        return next.run(request).await;
    }
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = hosts.next();
    let header_authority = host
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<axum::http::uri::Authority>().ok());
    let uri_authority = request.uri().authority();
    let trusted_host = hosts.next().is_none()
        && host.is_none_or(|_| header_authority.as_ref().is_some_and(local_authority))
        && uri_authority.is_none_or(local_authority)
        && header_authority
            .as_ref()
            .zip(uri_authority)
            .is_none_or(|(host, uri)| host == uri);

    let mut fetch_sites = headers.get_all("sec-fetch-site").iter();
    let browser_same_origin = fetch_sites
        .next()
        .is_none_or(|value| value == "same-origin")
        && fetch_sites.next().is_none();
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let origin_matches = origins.next().is_none_or(|origin| {
        uri_authority
            .or(header_authority.as_ref())
            .is_some_and(|authority| origin == format!("http://{authority}").as_str())
    }) && origins.next().is_none();
    if trusted_host && browser_same_origin && origin_matches {
        return next.run(request).await;
    }
    tracing::warn!("rejected a cross-origin management request");
    (StatusCode::FORBIDDEN, "cross-origin request rejected").into_response()
}

fn local_authority(authority: &axum::http::uri::Authority) -> bool {
    let host = authority.host();
    let valid_port = authority.as_str() == host
        || authority
            .as_str()
            .strip_prefix(host)
            .is_some_and(|rest| rest.starts_with(':') && authority.port_u16().is_some());
    valid_port
        && (host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()))
}

fn cursor_renderer_origin(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return false;
    };
    origins.next().is_none() && origin.as_bytes() == CURSOR_RENDERER_ORIGIN.as_bytes()
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        routing::get,
        Router,
    };
    use tower::ServiceExt;

    use super::same_origin;

    fn router() -> Router {
        Router::new()
            .route("/x", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(same_origin))
    }

    async fn status(host: Option<&str>, fetch_site: Option<&str>) -> StatusCode {
        let mut request = Request::builder().uri("/x");
        if let Some(host) = host {
            request = request.header("host", host);
        }
        if let Some(fetch_site) = fetch_site {
            request = request.header("sec-fetch-site", fetch_site);
        }
        router()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    async fn status_with_origin(
        host: Option<&str>,
        fetch_site: Option<&str>,
        origin: &str,
    ) -> StatusCode {
        let mut request = Request::builder().uri("/x").header("origin", origin);
        if let Some(host) = host {
            request = request.header("host", host);
        }
        if let Some(fetch_site) = fetch_site {
            request = request.header("sec-fetch-site", fetch_site);
        }
        router()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn the_apps_own_page_and_plain_clients_are_allowed() {
        assert_eq!(
            status(Some("127.0.0.1:3001"), Some("same-origin")).await,
            StatusCode::OK
        );
        assert_eq!(
            status(Some("localhost:3001"), Some("same-origin")).await,
            StatusCode::OK
        );
        // curl and the desktop shell's own fetches send no Sec-Fetch-Site.
        assert_eq!(status(Some("127.0.0.1:3001"), None).await, StatusCode::OK);
        assert_eq!(status(None, None).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn invalid_host_metadata_is_not_equivalent_to_an_absent_header() {
        assert_eq!(
            status(Some("invalid host"), None).await,
            StatusCode::FORBIDDEN
        );
        let request = Request::builder()
            .uri("http://untrusted.invalid/x")
            .header("host", "127.0.0.1:3001")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router().oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn the_editor_renderer_origin_bypasses_the_browser_checks() {
        // Cursor's RPCs are proxied locally, so the Host stays api2.cursor.sh while the page origin is vscode-file://.
        assert_eq!(
            status_with_origin(
                Some("api2.cursor.sh"),
                Some("cross-site"),
                "vscode-file://vscode-app"
            )
            .await,
            StatusCode::OK
        );
        // A regular web page origin is still rejected.
        assert_eq!(
            status_with_origin(
                Some("127.0.0.1:3001"),
                Some("cross-site"),
                "https://evil.example"
            )
            .await,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn a_rebound_host_or_foreign_origin_is_rejected() {
        // DNS rebinding: the browser thinks it is talking to evil.example.
        assert_eq!(
            status(Some("evil.example:3001"), Some("same-origin")).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(Some("127.0.0.1:3001"), Some("cross-site")).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(Some("127.0.0.1:3001"), Some("same-site")).await,
            StatusCode::FORBIDDEN
        );
    }
}
