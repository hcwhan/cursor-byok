//! Reports a local, secret-free operational snapshot without loading call content.
use axum::{extract::State, http::header, response::IntoResponse, Json};
use serde_json::{json, Value};

use crate::{
    store::{now_ms, Store},
    Result,
};

use super::ControlService;

pub(super) async fn get(State(service): State<ControlService>) -> Result<impl IntoResponse> {
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(service.operational_snapshot().await?),
    ))
}

struct ProviderLabel {
    hash: String,
    name: String,
    provider_type: String,
    group_name: Option<String>,
}

impl ControlService {
    async fn operational_snapshot(&self) -> Result<Value> {
        let now = now_ms();
        let mut tx = self.store.pool().begin().await?;
        let mut window = Store::snapshot_provider_window(&mut tx, now).await?;
        let mut activity = Store::snapshot_activity(&mut tx, now).await?;
        tx.commit().await?;

        let secrets = self.diagnostic_secrets().await?;
        let redactor = secrets.redactor();
        for error in &mut activity.top_errors_24h {
            error.sample_call_id = redactor.redact(&error.sample_call_id, false);
            error.error_kind = redactor.redact(&error.error_kind, false);
            if let Some(message) = &mut error.sample_message {
                *message = redactor.redact(message, false);
                message.truncate(message.floor_char_boundary(2048));
            }
        }

        let providers = self
            .snapshot_providers()
            .await?
            .into_iter()
            .map(|model| {
                let metrics = window.remove(&model.hash).unwrap_or_default();
                json!({
                    "model_hash": redactor.redact(&model.hash, false),
                    "display_name": redactor.redact(&model.name, false),
                    "provider_type": redactor.redact(&model.provider_type, false),
                    "group_name": model.group_name.map(|name| redactor.redact(&name, false)),
                    "calls_24h": metrics.calls_24h,
                    "success_rate_24h": metrics.success_rate_24h,
                    "p50_ttft_ms_24h": metrics.p50_ttft_ms_24h,
                    "p95_ttft_ms_24h": metrics.p95_ttft_ms_24h,
                    "cache_read_ratio_24h": metrics.cache_read_ratio_24h,
                    "total_tokens_24h": metrics.total_tokens_24h,
                })
            })
            .collect::<Vec<_>>();

        Ok(json!({
            "generated_at_ms": now,
            "version": redactor.redact(&self.app_version, false),
            "service": {
                "uptime_ms": now.saturating_sub(self.started_at_ms).max(0),
            },
            "providers": providers,
            "activity": activity,
        }))
    }

    async fn snapshot_providers(&self) -> Result<Vec<ProviderLabel>> {
        Ok(self
            .store
            .configured_models()
            .await?
            .into_iter()
            .map(|model| {
                let provider_type = model.provider_type().as_str().replace('-', "_");
                ProviderLabel {
                    hash: model.model_hash,
                    name: model.display_name,
                    provider_type,
                    group_name: model.group_name,
                }
            })
            .collect())
    }
}
