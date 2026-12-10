//! Serves Pi installation, Google sign-in and catalog management through the control API.
use axum::{extract::State, http::StatusCode, Json};

use super::ControlService;
use crate::{
    provider::pi::types::{
        PiAuthStatus, PiCatalog, PiConnect, PiCustomize, PiLoginCallback, PiRuntimeStatus, PiStatus,
    },
    Result,
};

pub(super) async fn status(State(service): State<ControlService>) -> Result<Json<PiStatus>> {
    Ok(Json(service.pi.status().await?))
}

pub(super) async fn install(
    State(service): State<ControlService>,
) -> Result<Json<PiRuntimeStatus>> {
    Ok(Json(service.pi.install().await?))
}

pub(super) async fn cancel_install(
    State(service): State<ControlService>,
) -> Result<Json<PiRuntimeStatus>> {
    Ok(Json(service.pi.cancel_install().await?))
}

pub(super) async fn start_login(
    State(service): State<ControlService>,
) -> Result<Json<PiAuthStatus>> {
    Ok(Json(service.pi.start_login().await?))
}

pub(super) async fn submit_login_callback(
    State(service): State<ControlService>,
    Json(input): Json<PiLoginCallback>,
) -> Result<Json<PiAuthStatus>> {
    Ok(Json(
        service
            .pi
            .submit_login_callback(&input.callback_url)
            .await?,
    ))
}

pub(super) async fn cancel_login(
    State(service): State<ControlService>,
) -> Result<Json<PiAuthStatus>> {
    Ok(Json(service.pi.cancel_login().await?))
}

pub(super) async fn logout(State(service): State<ControlService>) -> Result<Json<PiAuthStatus>> {
    Ok(Json(service.pi.logout().await?))
}

pub(super) async fn connect(
    State(service): State<ControlService>,
    Json(input): Json<PiConnect>,
) -> Result<Json<PiStatus>> {
    Ok(Json(service.pi.connect(input).await?))
}

pub(super) async fn disconnect(State(service): State<ControlService>) -> Result<StatusCode> {
    service.pi.disconnect().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn select(
    State(service): State<ControlService>,
    Json(ids): Json<Vec<String>>,
) -> Result<StatusCode> {
    service.pi.select(ids).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn customize(
    State(service): State<ControlService>,
    Json(input): Json<PiCustomize>,
) -> Result<Json<Option<PiCatalog>>> {
    Ok(Json(service.pi.customize(input).await?))
}
