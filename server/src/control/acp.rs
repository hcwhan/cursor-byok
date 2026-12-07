//! Manages the built-in Antigravity (ACP) channel without editing manual providers.
use super::ControlService;
use crate::{
    provider::acp::{Catalog, Connect, Customize},
    Result,
};
use axum::{extract::State, http::StatusCode, Json};

pub(super) async fn status(State(service): State<ControlService>) -> Result<Json<Option<Catalog>>> {
    Ok(Json(service.antigravity.catalog().await?))
}

pub(super) async fn connect(
    State(service): State<ControlService>,
    Json(input): Json<Connect>,
) -> Result<StatusCode> {
    service.antigravity.connect(input).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn disconnect(State(service): State<ControlService>) -> Result<StatusCode> {
    service.antigravity.disconnect().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn select(
    State(service): State<ControlService>,
    Json(ids): Json<Vec<String>>,
) -> Result<StatusCode> {
    service.antigravity.select(ids).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn customize(
    State(service): State<ControlService>,
    Json(input): Json<Customize>,
) -> Result<Json<Option<Catalog>>> {
    service.antigravity.customize(input).await?;
    Ok(Json(service.antigravity.catalog().await?))
}
