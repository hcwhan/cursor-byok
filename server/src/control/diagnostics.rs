//! Projects call timing and conversation costs with credential redaction.
use std::collections::{BTreeMap, HashSet};

use axum::{
    extract::{Path, State},
    http::header,
    response::IntoResponse,
    Json,
};
use serde_json::{json, Value};
use sqlx::SqliteConnection;
use url::Url;

use crate::{
    model::{CredentialRedactor, LlmCallSummary},
    store::{call_input_parts, Store},
    Error, Result,
};

use super::ControlService;

pub(super) async fn flame(
    State(service): State<ControlService>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse> {
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(service.call_flame(&id).await?),
    ))
}

pub(super) async fn cost(
    State(service): State<ControlService>,
    Path(conversation_id): Path<String>,
) -> Result<impl IntoResponse> {
    let mut tx = service.store.pool().begin().await?;
    let (mut cost, _) = read_cost(&mut tx, &conversation_id).await?;
    tx.commit().await?;
    let secrets = service.diagnostic_secrets().await?;
    scrub_json(&mut cost, &secrets.redactor());
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(cost)))
}

impl ControlService {
    async fn call_flame(&self, id: &str) -> Result<Value> {
        let call = self
            .store
            .diagnostic_call(id)
            .await?
            .ok_or_else(|| Error::RunNotFound("provider call".into()))?;
        let first_event_ms = call.first_event_at_ms.map(|event| {
            event
                .saturating_sub(call.request_started_at_ms.unwrap_or(call.created_at_ms))
                .max(0)
        });

        let mut result = json!({
            "call_id": call.call_id,
            "conversation_id": optional_id(&call.conversation_id),
            "model_display_name": call.display_name,
            "provider_type": call.provider_type,
            "status": call_status(&call.status),
            "started_at_ms": call.created_at_ms,
            "finished_at_ms": call.finished_at_ms,
            "duration_ms": call.duration_ms,
            "queue_ms": call.queue_ms,
            "ttfb_ms": call.ttfb_ms,
            "first_event_ms": first_event_ms,
            "ttfr_ms": call.ttfr_ms,
            "ttft_ms": call.ttft_ms,
            "input_tokens": call.input_tokens,
            "cache_read_tokens": call.cache_read_tokens,
            "cache_write_tokens": call.cache_write_tokens,
            "output_tokens": call.output_tokens,
            "cache_hit_ratio": call_cache_ratio(&call),
            "phases": phases(&call),
        });
        let secrets = self.diagnostic_secrets().await?;
        scrub_json(&mut result, &secrets.redactor());
        Ok(result)
    }

    pub(super) async fn diagnostic_secrets(&self) -> Result<DiagnosticSecrets> {
        let mut secrets = DiagnosticSecrets::default();
        let models = self.store.configured_models().await?;
        for model in models {
            secrets.values.push(model.api_key);
            secrets.observe_headers(&model.custom_headers);
            secrets.observe_url(&model.base_url);
        }
        let proxy = self.store.proxy_settings_secret().await?;
        secrets.values.push(proxy.password);
        secrets.observe_url(&proxy.address);
        Ok(secrets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{OfficialCallAgent, OfficialCallStart};

    #[tokio::test]
    async fn official_summary_projects_into_cost_and_flame_views() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        store
            .start_official_call_at(OfficialCallStart {
                request_id: "official-view",
                attempt: 3,
                conversation_id: Some("conv-view"),
                model_id: Some("model-view"),
                agent: OfficialCallAgent::new(Some("root"), None),
                request_bytes: 12,
                received_at_ms: 1_000,
            })
            .await
            .unwrap();
        store
            .start_official_call_response_at("official-view", 3, 200, 1_050)
            .await
            .unwrap();
        store
            .finish_official_call_at("official-view", 3, None, 34, 2, 1_300)
            .await
            .unwrap();

        let service = crate::control::test_support::test_service(store.clone());
        let flame = service.call_flame("cursor:official-view").await.unwrap();
        assert_eq!(flame["ttfb_ms"], 50);
        assert_eq!(flame["duration_ms"], 300);
        assert_eq!(flame["status"], "completed");
        let phases = flame["phases"].as_array().unwrap();
        assert_eq!(phases.len(), 2);
        assert_eq!(phases[0]["name"], "ttfb");
        assert_eq!(phases[0]["duration_ms"], 50);
        assert_eq!(phases[1]["name"], "stream");
        assert_eq!(phases[1]["duration_ms"], 250);

        let mut tx = store.pool().begin().await.unwrap();
        let (cost, calls) = read_cost(&mut tx, "conv-view").await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(cost["call_count"], 1);
        assert_eq!(cost["by_model"][0]["calls"], 1);
        assert_eq!(cost["total_input_tokens"], Value::Null);
        assert_eq!(cost["total_cache_read_tokens"], Value::Null);
        assert_eq!(cost["total_cache_write_tokens"], Value::Null);
        assert_eq!(cost["total_output_tokens"], Value::Null);
        assert_eq!(cost["cache_hit_ratio"], Value::Null);
        assert_eq!(cost["by_model"][0]["input_tokens"], Value::Null);
        assert_eq!(cost["by_model"][0]["cache_read_tokens"], Value::Null);
        assert_eq!(cost["by_model"][0]["output_tokens"], Value::Null);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id, "cursor:official-view");
    }

    #[tokio::test]
    async fn cost_keeps_cache_ratio_and_mixed_totals_unknown_until_all_calls_report() {
        use crate::model::{NewLlmCall, ProviderType};

        let (_directory, store) = crate::store::testing::temp_store().await;
        store
            .start_llm_call(&NewLlmCall {
                call_id: "partial-cache".into(),
                run_id: "partial-run".into(),
                conversation_id: "partial-conversation".into(),
                provider_call_index: 0,
                model_hash: "partial-model-hash".into(),
                provider_type: ProviderType::OpenAiResponses,
                provider_url: "https://example.test".into(),
                request_type: ProviderType::OpenAiResponses,
                request_url: "https://example.test/v1/responses".into(),
                model_id: "partial-model".into(),
                display_name: "Partial Model".into(),
                reasoning_effort: None,
                fast: false,
                message_count: 1,
                tool_count: 0,
            })
            .await
            .unwrap();
        store
            .record_llm_usage(
                "partial-cache",
                crate::model::Usage {
                    input_tokens: Some(1_000),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let service = crate::control::test_support::test_service(store.clone());
        let flame = service.call_flame("partial-cache").await.unwrap();
        assert_eq!(flame["cache_hit_ratio"], Value::Null);

        let mut tx = store.pool().begin().await.unwrap();
        let (cost, _) = read_cost(&mut tx, "partial-conversation").await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(cost["total_input_tokens"], 1_000);
        assert_eq!(cost["total_cache_read_tokens"], Value::Null);
        assert_eq!(cost["total_output_tokens"], Value::Null);
        assert_eq!(cost["cache_hit_ratio"], Value::Null);
        assert_eq!(cost["by_model"][0]["input_tokens"], 1_000);
        assert_eq!(cost["by_model"][0]["cache_read_tokens"], Value::Null);
        assert_eq!(cost["by_model"][0]["output_tokens"], Value::Null);

        store
            .start_official_call_at(OfficialCallStart {
                request_id: "official-mixed",
                attempt: 5,
                conversation_id: Some("partial-conversation"),
                model_id: Some("partial-model"),
                agent: OfficialCallAgent::new(Some("root"), None),
                request_bytes: 12,
                received_at_ms: 2_000,
            })
            .await
            .unwrap();
        store
            .start_official_call_response_at("official-mixed", 5, 200, 2_050)
            .await
            .unwrap();
        store
            .finish_official_call_at("official-mixed", 5, None, 34, 2, 2_300)
            .await
            .unwrap();
        let mut tx = store.pool().begin().await.unwrap();
        let (cost, _) = read_cost(&mut tx, "partial-conversation").await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(cost["call_count"], 2);
        for field in [
            "total_input_tokens",
            "total_cache_read_tokens",
            "total_output_tokens",
            "cache_hit_ratio",
        ] {
            assert_eq!(cost[field], Value::Null, "{field}");
        }
    }

    #[tokio::test]
    async fn anthropic_incomplete_cache_components_keep_input_totals_and_ratio_unknown() {
        use crate::model::{NewLlmCall, ProviderType, Usage};

        let (_directory, store) = crate::store::testing::temp_store().await;
        store
            .start_llm_call(&NewLlmCall {
                call_id: "anthropic-partial".into(),
                run_id: "anthropic-run".into(),
                conversation_id: "anthropic-conversation".into(),
                provider_call_index: 0,
                model_hash: "anthropic-model-hash".into(),
                provider_type: ProviderType::Anthropic,
                provider_url: "https://example.test".into(),
                request_type: ProviderType::Anthropic,
                request_url: "https://example.test/v1/messages".into(),
                model_id: "anthropic-model".into(),
                display_name: "Anthropic Model".into(),
                reasoning_effort: None,
                fast: false,
                message_count: 1,
                tool_count: 0,
            })
            .await
            .unwrap();
        store
            .record_llm_usage(
                "anthropic-partial",
                Usage {
                    input_tokens: Some(1_000),
                    cache_read_tokens: Some(100),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let service = crate::control::test_support::test_service(store.clone());
        let flame = service.call_flame("anthropic-partial").await.unwrap();
        assert_eq!(flame["cache_hit_ratio"], Value::Null);
        let mut tx = store.pool().begin().await.unwrap();
        let (cost, calls) = read_cost(&mut tx, "anthropic-conversation").await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(cost["total_input_tokens"], Value::Null);
        assert_eq!(cost["total_cache_read_tokens"], 100);
        assert_eq!(cost["total_cache_write_tokens"], Value::Null);
        assert_eq!(cost["cache_hit_ratio"], Value::Null);
        assert_eq!(cost["by_model"][0]["input_tokens"], Value::Null);
        assert_eq!(cost["calls"][0]["input_tokens"], Value::Null);
        assert_eq!(calls.len(), 1);
        let summary = store
            .llm_call_summary(&crate::store::LlmCallFilter {
                time: i64::MIN..=i64::MAX,
                status: "all",
                model: None,
                conversation_id: None,
                agent: None,
                error_kind: None,
                search: None,
            })
            .await
            .unwrap();
        assert_eq!(summary.total_input_tokens, 0);
        assert_eq!(summary.points_total, 0);
    }
}

fn call_status(status: &str) -> &str {
    if status == "error" {
        "failed"
    } else {
        status
    }
}

fn optional_id(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

fn phases(call: &LlmCallSummary) -> Vec<Value> {
    let mut start_ms = 0;
    [
        ("queue", call.queue_ms),
        ("ttfb", call.ttfb_ms),
        ("first_valid", call.ttfr_ms),
        ("ttft", call.ttft_ms),
        ("stream", call.duration_ms),
    ]
    .into_iter()
    .filter_map(|(name, time)| {
        let mut end_ms = time?.max(start_ms);
        if let Some(duration) = call.duration_ms {
            end_ms = end_ms.min(duration.max(0));
        }
        let segment = json!({
            "name": name, "start_ms": start_ms, "end_ms": end_ms, "duration_ms": end_ms - start_ms,
        });
        start_ms = end_ms;
        Some(segment)
    })
    .collect()
}

fn call_input_tokens(call: &LlmCallSummary) -> (i64, i64, Option<i64>) {
    let context = call
        .usage
        .as_ref()
        .and_then(|usage| usage.get("context_input_tokens"))
        .and_then(Value::as_i64);
    let (read, write, _, total) = call_input_parts(
        &call.request_type,
        call.input_tokens,
        call.cache_read_tokens,
        call.cache_write_tokens,
        context,
    );
    let clamp = |value: u64| value.min(i64::MAX as u64) as i64;
    (clamp(read), clamp(write), total.map(clamp))
}

fn call_cache_ratio(call: &LlmCallSummary) -> Option<f64> {
    let (read, _, total_input) = call_input_tokens(call);
    if call.cache_read_tokens.is_some() {
        total_input.and_then(|total| cache_ratio(read, total))
    } else {
        None
    }
}

fn cache_ratio(read: i64, input: i64) -> Option<f64> {
    (input > 0).then(|| (read.max(0) as f64 / input as f64).min(1.0))
}

#[derive(Default)]
struct Totals {
    calls: usize,
    input: i64,
    read: i64,
    write: i64,
    output: i64,
    missing_input: bool,
    missing_read: bool,
    missing_write: bool,
    missing_output: bool,
    duration: i64,
    latency_count: usize,
    latency_sum: f64,
    costs: BTreeMap<String, f64>,
}

impl Totals {
    fn add(&mut self, call: &LlmCallSummary, currency: Option<&str>, cost: Option<f64>) {
        self.calls += 1;
        let (read, write, total_input) = call_input_tokens(call);
        self.missing_input |= total_input.is_none();
        self.missing_read |= call.cache_read_tokens.is_none();
        self.missing_write |= call.cache_write_tokens.is_none();
        self.missing_output |= call.output_tokens.is_none();
        self.input = self.input.saturating_add(total_input.unwrap_or(0));
        self.read = self.read.saturating_add(read);
        self.write = self.write.saturating_add(write);
        self.output = self
            .output
            .saturating_add(call.output_tokens.unwrap_or(0).max(0));
        self.duration = self
            .duration
            .saturating_add(call.duration_ms.unwrap_or(0).max(0));
        if let Some(ttft) = call.ttft_ms {
            self.latency_count += 1;
            self.latency_sum += ttft as f64;
        }
        if let (Some(currency), Some(cost)) = (currency, cost) {
            *self.costs.entry(currency.to_owned()).or_default() += cost;
        }
    }
}

async fn read_cost(tx: &mut SqliteConnection, id: &str) -> Result<(Value, Vec<LlmCallSummary>)> {
    let records = Store::conversation_priced_calls(tx, id).await?;
    if records.is_empty() {
        return Err(Error::RunNotFound("conversation calls".into()));
    }
    let mut runs: HashSet<_> = Store::conversation_run_ids(tx, id)
        .await?
        .into_iter()
        .collect();
    let hotspots = Store::conversation_tool_hotspots(tx, id).await?;
    let mut total = Totals::default();
    let mut models: BTreeMap<(_, _, _), (&LlmCallSummary, Totals)> = BTreeMap::new();
    let mut calls = Vec::with_capacity(records.len());
    for record in &records {
        let call = &record.call;
        if let Some(run) = optional_id(&call.run_id) {
            runs.insert(run.to_owned());
        }
        total.add(call, record.currency.as_deref(), record.estimated_cost);
        let hash = call.model_hash.as_deref();
        let key = if hash.is_some() {
            (hash, "", "")
        } else {
            (None, call.provider_type.as_str(), call.model_id.as_str())
        };
        models
            .entry(key)
            .or_insert_with(|| (call, Totals::default()))
            .1
            .add(call, record.currency.as_deref(), record.estimated_cost);
        calls.push(json!({
            "call_id": call.call_id,
            "run_id": optional_id(&call.run_id),
            "model_display_name": call.display_name,
            "status": call_status(&call.status),
            "created_at_ms": call.created_at_ms,
            "duration_ms": call.duration_ms,
            "ttft_ms": call.ttft_ms,
            "input_tokens": call_input_tokens(call).2,
            "cache_read_tokens": call.cache_read_tokens,
            "output_tokens": call.output_tokens,
            "estimated_cost": record.estimated_cost,
            "currency": record.currency,
            "error_message": call.error_message,
        }));
    }
    let mut grouped: Vec<_> = models.into_values().collect();
    grouped.sort_by(|(left, a), (right, b)| {
        b.calls
            .cmp(&a.calls)
            .then(left.display_name.cmp(&right.display_name))
    });
    let by_model = grouped.into_iter().map(|(model, usage)| {
        // A model can have call history at two prices in different currencies.
        // The per-currency totals still account for both; never add them together.
        let price = (usage.costs.len() == 1).then(|| usage.costs.first_key_value()).flatten();
        json!({
            "model_hash": model.model_hash,
            "display_name": model.display_name,
            "calls": usage.calls,
            "input_tokens": (!usage.missing_input).then_some(usage.input),
            "cache_read_tokens": (!usage.missing_read).then_some(usage.read),
            "output_tokens": (!usage.missing_output).then_some(usage.output),
            "avg_ttft_ms": (usage.latency_count > 0).then(|| usage.latency_sum / usage.latency_count as f64),
            "total_cost": price.map(|(_, cost)| cost),
            "currency": price.map(|(currency, _)| currency),
        })
    }).collect::<Vec<_>>();
    let costs = total
        .costs
        .into_iter()
        .map(|(currency, amount)| json!({"currency": currency, "total_cost": amount}))
        .collect::<Vec<_>>();
    let cost = json!({
        "conversation_id": id,
        "run_count": runs.len(),
        "call_count": total.calls,
        "total_input_tokens": (!total.missing_input).then_some(total.input),
        "total_cache_read_tokens": (!total.missing_read).then_some(total.read),
        "total_cache_write_tokens": (!total.missing_write).then_some(total.write),
        "total_output_tokens": (!total.missing_output).then_some(total.output),
        "cache_hit_ratio": if !total.missing_input && !total.missing_read {
            cache_ratio(total.read, total.input)
        } else {
            None
        },
        "total_duration_ms": total.duration,
        "costs_by_currency": costs,
        "by_model": by_model,
        "tool_hotspots": hotspots,
        "calls": calls,
    });
    Ok((
        cost,
        records.into_iter().map(|record| record.call).collect(),
    ))
}

#[derive(Default)]
pub(super) struct DiagnosticSecrets {
    values: Vec<String>,
}

impl DiagnosticSecrets {
    pub(super) fn redactor(&self) -> CredentialRedactor {
        CredentialRedactor::new(self.values.iter().map(String::as_str))
    }

    pub(super) fn observe_headers(&mut self, value: &Value) {
        self.add_values(value);
    }

    fn add_values(&mut self, value: &Value) {
        match value {
            Value::String(value) => self.values.push(value.clone()),
            Value::Number(value) => self.values.push(value.to_string()),
            Value::Array(items) => items.iter().for_each(|item| self.add_values(item)),
            Value::Object(fields) => fields.values().for_each(|item| self.add_values(item)),
            _ => {}
        }
    }

    pub(super) fn observe_url(&mut self, value: &str) {
        if let Ok(url) = Url::parse(value) {
            self.values.push(url.username().to_owned());
            self.values.extend(url.password().map(str::to_owned));
            self.values
                .extend(url.query_pairs().map(|(_, val)| val.into_owned()));
        }
    }
}

fn scrub_json(value: &mut Value, redactor: &CredentialRedactor) {
    match value {
        Value::String(text) => *text = redactor.redact(text, false),
        Value::Array(items) => items.iter_mut().for_each(|item| scrub_json(item, redactor)),
        Value::Object(fields) => {
            for value in fields.values_mut() {
                scrub_json(value, redactor);
            }
        }
        _ => {}
    }
}
