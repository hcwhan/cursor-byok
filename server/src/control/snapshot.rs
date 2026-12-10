//! Reports a local, secret-free operational snapshot without loading call bodies.
use std::collections::BTreeMap;

use axum::{extract::State, http::header, response::IntoResponse, Json};
use serde_json::{json, Value};

use crate::{
    cursor::services::observability::trace_dropped_events,
    store::{now_ms, Store},
    Result,
};

use super::{diagnostics::redact_diagnostic_text, ControlService};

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

        let (
            remote,
            presets,
            detailed_logging,
            semantic_search,
            cache_warmup,
            minimal_mode,
            external,
            mut secrets,
        ) = tokio::try_join!(
            self.remote.status(),
            self.provider_presets(),
            self.store.detailed_logging(),
            self.store.semantic_search_enabled(),
            self.store.cache_warmup_enabled(),
            self.store.minimal_mode_enabled(),
            self.store.external_api_settings(),
            self.diagnostic_secrets(),
        )?;
        let rules = self.faults.list();
        let modes = rules
            .iter()
            .map(|rule| (rule.model_hash.as_str(), rule.mode))
            .collect::<BTreeMap<_, _>>();

        // Old detailed logs can contain keys that are no longer configured.
        for error in &activity.top_errors_24h {
            if let Some(headers) = &error.headers_json {
                secrets.observe_headers(&serde_json::from_str(headers)?, false);
            }
            secrets.observe_url(&error.request_url);
            if let Some(message) = &error.sample_message {
                secrets.observe_text(message);
            }
        }
        let redactor = secrets.redactor();
        for error in &mut activity.top_errors_24h {
            error.sample_call_id = redact_diagnostic_text(&error.sample_call_id, &redactor);
            error.error_kind = redact_diagnostic_text(&error.error_kind, &redactor);
            if let Some(message) = &mut error.sample_message {
                *message = redact_diagnostic_text(message, &redactor);
                message.truncate(message.floor_char_boundary(2048));
            }
        }

        let providers = self
            .snapshot_providers()
            .await?
            .into_iter()
            .map(|model| {
                let metrics = window.remove(&model.hash).unwrap_or_default();
                let mode = modes.get(model.hash.as_str());
                json!({
                    "model_hash": redactor.redact(&model.hash, false),
                    "display_name": redact_diagnostic_text(&model.name, &redactor),
                    "provider_type": redact_diagnostic_text(&model.provider_type, &redactor),
                    "group_name": model.group_name.map(|name| redact_diagnostic_text(&name, &redactor)),
                    "fault_mode": mode,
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
                "remote_enabled": remote.enabled,
                "remote_devices": remote.devices.len(),
                "active_fault_rules": rules.len(),
                "trace_dropped_events": trace_dropped_events(),
            },
            "providers": providers,
            "activity": activity,
            "gates": {
                "detailed_logging": detailed_logging,
                "semantic_search": semantic_search,
                "cache_warmup": cache_warmup,
                "minimal_mode": minimal_mode,
                "external_api": external.enabled,
            },
            "presets": {
                "active_preset_id": presets.active_preset_id,
                "total": presets.presets.len(),
            },
        }))
    }

    async fn snapshot_providers(&self) -> Result<Vec<ProviderLabel>> {
        let mut providers = self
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
            .collect::<Vec<_>>();
        providers.extend(
            self.plugins
                .configured_models()
                .await
                .into_iter()
                .map(|model| ProviderLabel {
                    hash: model.id,
                    name: model.display_name,
                    provider_type: model.provider_type.replace('-', "_"),
                    group_name: Some(model.plugin_name),
                }),
        );
        Ok(providers)
    }
}
