//! Exposes the process-local provider fault drill rules on the control API.
use axum::{
    extract::{Path, State},
    Json,
};
use serde::Serialize;

use crate::{
    provider::fault::{FaultInput, FaultView},
    Result,
};

use super::{diagnostics::redact_diagnostic_text, ControlService};

#[derive(Serialize)]
pub(super) struct Faults {
    rules: Vec<FaultView>,
}

pub(super) async fn list(State(service): State<ControlService>) -> Json<Faults> {
    Json(Faults {
        rules: service.faults.list(),
    })
}

pub(super) async fn update(
    State(service): State<ControlService>,
    Json(input): Json<FaultInput>,
) -> Result<Json<Faults>> {
    Ok(Json(service.set_provider_fault(input).await?))
}

pub(super) async fn remove(
    State(service): State<ControlService>,
    Path(model_hash): Path<String>,
) -> Json<Faults> {
    Json(Faults {
        rules: service.faults.remove(&model_hash),
    })
}

pub(super) async fn clear(State(service): State<ControlService>) -> Json<Faults> {
    service.faults.clear();
    Json(Faults { rules: Vec::new() })
}

impl ControlService {
    async fn set_provider_fault(&self, mut input: FaultInput) -> Result<Faults> {
        input.validate()?;
        if let Some(message) = input.message.as_mut() {
            let mut secrets = self.diagnostic_secrets().await?;
            secrets.observe_text(message);
            *message = redact_diagnostic_text(message, &secrets.redactor());
        }
        Ok(Faults {
            rules: self.faults.replace(input),
        })
    }
}
