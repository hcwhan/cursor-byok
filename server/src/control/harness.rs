//! Implements local application control endpoints.
use axum::{extract::State, Json};

use crate::{
    local_app::{CursorHarnessStatus, SetEnabled},
    Result,
};

use super::ControlService;

pub async fn status(State(service): State<ControlService>) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(service.cursor_harness().status().await?))
}

pub async fn initialize_ca(
    State(service): State<ControlService>,
) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(service.cursor_harness().initialize_ca().await?))
}

pub async fn set_enabled(
    State(service): State<ControlService>,
    Json(input): Json<SetEnabled>,
) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(
        service.cursor_harness().set_enabled(input.enabled).await?,
    ))
}

#[derive(serde::Deserialize)]
pub struct SetDaemonGuard {
    pub enabled: bool,
}

pub async fn set_daemon_guard(
    State(service): State<ControlService>,
    Json(input): Json<SetDaemonGuard>,
) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(
        service
            .cursor_harness()
            .set_agent_host_guard(input.enabled)
            .await?,
    ))
}

pub async fn prepare_ssh_agent(
    State(service): State<ControlService>,
) -> Result<impl axum::response::IntoResponse> {
    let setup = service.cursor_harness().prepare_ssh_agent().await?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(setup),
    ))
}

pub async fn stop_stale_daemon(
    State(service): State<ControlService>,
) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(service.cursor_harness().stop_stale_daemon().await?))
}

pub async fn dismiss_stale_daemon(
    State(service): State<ControlService>,
) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(service.cursor_harness().dismiss_stale_daemon().await?))
}

pub async fn workspace_extension_status(
    State(service): State<ControlService>,
) -> Result<Json<crate::local_app::WorkspaceExtensionStatus>> {
    Ok(Json(
        service
            .cursor_harness()
            .workspace_extension_status()
            .await?,
    ))
}

pub async fn install_workspace_extension(
    State(service): State<ControlService>,
) -> Result<Json<crate::local_app::WorkspaceExtensionStatus>> {
    Ok(Json(
        service
            .cursor_harness()
            .install_workspace_extension()
            .await?,
    ))
}

#[derive(serde::Serialize)]
pub struct SavedVsix {
    saved_to: String,
}

pub async fn save_workspace_extension_vsix(
    State(service): State<ControlService>,
) -> Result<Json<SavedVsix>> {
    let path = service
        .cursor_harness()
        .save_workspace_extension_vsix()
        .await?;
    Ok(Json(SavedVsix {
        saved_to: path.to_string_lossy().into_owned(),
    }))
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    use crate::store::Store;

    #[tokio::test]
    async fn daemon_guard_route_updates_the_status() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        // Keep the route test from starting a real supervisor.
        store.set_cursor_takeover_enabled(false).await.unwrap();

        let service = super::super::test_support::test_service(store.clone());
        let app = super::super::api_router(service);

        for (enabled, expected) in [(false, false), (true, true)] {
            let response = app
                .clone()
                .oneshot(
                    Request::put("/__byok-api__/api/harness/cursor/daemon-guard")
                        .header("content-type", "application/json")
                        .body(Body::from(format!(r#"{{"enabled":{enabled}}}"#)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["daemon_guard_enabled"].as_bool(), Some(expected));
            assert!(body["agent_host"].is_null());
            assert_eq!(store.agent_host_guard_enabled().await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn the_stale_daemon_routes_answer_without_takeover() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        // Without takeover no supervisor exists, which is the state the routes
        // have to report instead of panicking.
        store.set_cursor_takeover_enabled(false).await.unwrap();

        let service = super::super::test_support::test_service(store);
        let app = super::super::api_router(service);

        // Dismissing a dialog that is not open is a no-op.
        let response = app
            .clone()
            .oneshot(
                Request::post("/__byok-api__/api/harness/cursor/stale-daemon/dismiss")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Stopping needs a supervisor, so the route explains what is missing.
        let response = app
            .oneshot(
                Request::post("/__byok-api__/api/harness/cursor/stale-daemon/stop")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "invalid_argument");
    }
}
