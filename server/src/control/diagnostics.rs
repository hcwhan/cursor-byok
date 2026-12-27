//! Projects call timing, conversation costs, and credential-scrubbed diagnostic exports.
use std::{
    collections::{BTreeMap, HashSet},
    ops::Range,
    sync::LazyLock,
};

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
    model::{
        is_sensitive_header, CredentialRedactor, CursorRunTraceArtifact, LlmCallResponseChunk,
        LlmCallSummary,
    },
    store::{now_ms, Store},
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
    let (mut cost, calls) = read_cost(&mut tx, &conversation_id).await?;
    let headers = Store::conversation_error_headers(&mut tx, &conversation_id).await?;
    tx.commit().await?;
    let mut secrets = service.diagnostic_secrets().await?;
    for headers in headers {
        secrets.observe_headers(&serde_json::from_str(&headers)?, false);
    }
    for call in &calls {
        secrets.observe_call(call);
    }
    scrub_json(&mut cost, &secrets.redactor(), &secrets.header_names, false);
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(cost)))
}

pub(super) async fn diagnostic_pack(
    State(service): State<ControlService>,
    Path(conversation_id): Path<String>,
) -> Result<impl IntoResponse> {
    let pack = service
        .conversation_diagnostic_pack(&conversation_id)
        .await?;
    let safe_id: String = pack["conversation_id"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .take(72)
        .collect();
    let name = if safe_id.is_empty() {
        "conversation"
    } else {
        &safe_id
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/json".to_owned()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"diagnostic-{name}.json\""),
            ),
        ],
        serde_json::to_string_pretty(&pack)?,
    ))
}

impl ControlService {
    async fn call_flame(&self, id: &str) -> Result<Value> {
        let call = self
            .store
            .diagnostic_call(id)
            .await?
            .ok_or_else(|| Error::RunNotFound("provider call".into()))?;
        let timing = if !call.detailed {
            Vec::new()
        } else if let Some(request_id) = id.strip_prefix("cursor:") {
            self.store.cursor_trace_chunk_timing(request_id).await?
        } else {
            self.store.llm_chunk_timing(id).await?
        };
        let first_event_ms = timing.first().map(|(_, offset, _)| *offset).or_else(|| {
            call.first_event_at_ms.map(|event| {
                event
                    .saturating_sub(call.request_started_at_ms.unwrap_or(call.created_at_ms))
                    .max(0)
            })
        });
        let mut previous = 0;
        let chunks = timing
            .into_iter()
            .map(|(seq, offset, bytes)| {
                let delta = offset.saturating_sub(previous).max(0);
                previous = offset;
                json!({"seq": seq, "offset_ms": offset, "delta_ms": delta, "bytes": bytes})
            })
            .collect::<Vec<_>>();

        let mut result = json!({
            "call_id": call.call_id,
            "conversation_id": optional_id(&call.conversation_id),
            "model_display_name": call.display_name,
            "provider_type": call.provider_type,
            "status": call_status(&call.status),
            "detailed": call.detailed,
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
            "cache_hit_ratio": cache_ratio(call.cache_read_tokens.unwrap_or(0), prompt_input(&call)),
            "phases": phases(&call),
            "chunks": chunks,
        });
        let secrets = self.diagnostic_secrets().await?;
        scrub_json(
            &mut result,
            &secrets.redactor(),
            &secrets.header_names,
            false,
        );
        Ok(result)
    }

    async fn conversation_diagnostic_pack(&self, id: &str) -> Result<Value> {
        let mut secrets = self.diagnostic_secrets().await?;
        let mut tx = self.store.pool().begin().await?;
        let (mut cost, calls) = read_cost(&mut tx, id).await?;
        let mut requests: BTreeMap<_, _> = Store::conversation_requests(&mut tx, id)
            .await?
            .into_iter()
            .collect();
        let mut chunks: BTreeMap<String, Vec<LlmCallResponseChunk>> = BTreeMap::new();
        for (call_id, chunk) in Store::conversation_chunks(&mut tx, id).await? {
            chunks.entry(call_id).or_default().push(chunk);
        }
        let traces = Store::conversation_cursor_traces(&mut tx, id).await?;
        let mut artifacts: BTreeMap<String, Vec<CursorRunTraceArtifact>> = BTreeMap::new();
        if !traces.is_empty() {
            let ids = traces
                .iter()
                .map(|trace| &trace.request_id)
                .collect::<Vec<_>>();
            let ids = serde_json::to_string(&ids)?;
            for (request_id, artifact) in Store::cursor_trace_artifact_batch(&mut tx, &ids).await? {
                artifacts.entry(request_id).or_default().push(artifact);
            }
        }
        tx.commit().await?;

        // Discover credentials from all historical material before emitting any
        // of it. A header from one request can be echoed in a different event.
        for call in &calls {
            secrets.observe_call(call);
        }
        for trace in &traces {
            if let Some(message) = &trace.error_message {
                secrets.observe_text(message);
            }
        }
        for request in requests.values() {
            secrets.observe_headers(&request.headers, false);
            secrets.observe_json(&request.body);
        }
        for events in chunks.values() {
            secrets.observe_parts(events.iter().map(|chunk| chunk.data.as_str()));
        }
        for group in artifacts.values() {
            for artifact in group {
                secrets.observe_json(&artifact.metadata);
                // Standalone artifacts are independent documents, not chunks of
                // one JSON stream. Inspect each before joining stream fragments.
                if artifact.artifact_type != "run_sse_chunk" {
                    if let Some(text) = readable_text(&artifact.data) {
                        secrets.observe_text(text);
                    }
                }
            }
            secrets.observe_parts(
                group
                    .iter()
                    .filter(|artifact| artifact.artifact_type == "run_sse_chunk")
                    .filter_map(|artifact| readable_text(&artifact.data)),
            );
        }
        let redactor = secrets.redactor();
        let names = &secrets.header_names;
        scrub_json(&mut cost, &redactor, names, false);

        let calls = calls
            .into_iter()
            .map(|call| {
                let mut request = requests.remove(&call.call_id);
                if let Some(request) = &mut request {
                    request.headers = json!({});
                    scrub_json(&mut request.body, &redactor, names, true);
                }
                let mut response_chunks = chunks.remove(&call.call_id).unwrap_or_default();
                scrub_parts(
                    response_chunks.iter_mut().map(|chunk| &mut chunk.data),
                    &redactor,
                );
                let mut summary = serde_json::to_value(call)?;
                scrub_json(&mut summary, &redactor, names, false);
                Ok(json!({"call": summary, "request": request, "response_chunks": response_chunks}))
            })
            .collect::<Result<Vec<_>>>()?;

        let traces = traces
            .into_iter()
            .map(|trace| {
                let exported = artifacts.remove(&trace.request_id).unwrap_or_default();
                let mut text_parts: Vec<_> = exported
                    .iter()
                    .map(|artifact| readable_text(&artifact.data).map(str::to_owned))
                    .collect();
                scrub_parts(text_parts.iter_mut().filter_map(Option::as_mut), &redactor);
                let artifacts = exported
                    .into_iter()
                    .zip(text_parts)
                    .map(|(mut artifact, text)| {
                        scrub_json(&mut artifact.metadata, &redactor, names, true);
                        json!({
                            "seq": artifact.seq,
                            "artifact_type": redact_diagnostic_text(&artifact.artifact_type, &redactor),
                            "source": redactor.redact(&artifact.source, false),
                            "metadata": artifact.metadata,
                            "created_at_ms": artifact.created_at_ms,
                            "byte_count": artifact.data.len(),
                            "encoding": if text.is_some() { "utf8" } else { "omitted" },
                            "data": text.unwrap_or_default(),
                        })
                    })
                    .collect::<Vec<_>>();
                let mut trace = serde_json::to_value(trace)?;
                scrub_json(&mut trace, &redactor, names, false);
                Ok(json!({"trace": trace, "artifacts": artifacts}))
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(json!({
            "exported_at_ms": now_ms(),
            "version": redactor.redact(&self.app_version, false),
            "conversation_id": redact_diagnostic_text(id, &redactor),
            "cost": cost,
            "calls": calls,
            "traces": traces,
            "redacted": true,
        }))
    }

    pub(super) async fn diagnostic_secrets(&self) -> Result<DiagnosticSecrets> {
        let mut secrets = DiagnosticSecrets::default();
        let models = self.store.configured_models().await?;
        for model in models {
            secrets.values.push(model.api_key);
            secrets.observe_headers(&model.custom_headers, true);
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

    #[tokio::test]
    async fn official_summary_projects_into_cost_and_flame_views() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        store
            .start_official_call_at(
                "official-view",
                3,
                Some("conv-view"),
                Some("model-view"),
                12,
                1_000,
            )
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
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id, "cursor:official-view");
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

fn prompt_input(call: &LlmCallSummary) -> i64 {
    let input = call.input_tokens.unwrap_or(0).max(0);
    let cached = call
        .cache_read_tokens
        .unwrap_or(0)
        .max(0)
        .saturating_add(call.cache_write_tokens.unwrap_or(0).max(0));
    if call.request_type == "anthropic" {
        input.saturating_add(cached)
    } else {
        input.max(cached)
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
    duration: i64,
    latency_count: usize,
    latency_sum: f64,
    costs: BTreeMap<String, f64>,
}

impl Totals {
    fn add(&mut self, call: &LlmCallSummary, currency: Option<&str>, cost: Option<f64>) {
        self.calls += 1;
        self.input = self.input.saturating_add(prompt_input(call));
        self.read = self
            .read
            .saturating_add(call.cache_read_tokens.unwrap_or(0).max(0));
        self.write = self
            .write
            .saturating_add(call.cache_write_tokens.unwrap_or(0).max(0));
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
            "input_tokens": call.input_tokens.map(|_| prompt_input(call)),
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
            "input_tokens": usage.input,
            "cache_read_tokens": usage.read,
            "output_tokens": usage.output,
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
        "total_input_tokens": total.input,
        "total_cache_read_tokens": total.read,
        "total_cache_write_tokens": total.write,
        "total_output_tokens": total.output,
        "cache_hit_ratio": cache_ratio(total.read, total.input),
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
    header_names: HashSet<String>,
}

impl DiagnosticSecrets {
    pub(super) fn redactor(&self) -> CredentialRedactor {
        CredentialRedactor::new(self.values.iter().map(String::as_str))
    }

    pub(super) fn observe_headers(&mut self, value: &Value, configured: bool) {
        if let Some(fields) = value.as_object() {
            for (name, value) in fields {
                if configured || !safe_header(name) {
                    self.observe_header(name, value);
                }
            }
        } else if let Some(fields) = value.as_array() {
            for entry in fields {
                if let Some((name, value)) = entry.get(0).and_then(Value::as_str).zip(entry.get(1))
                {
                    if configured || !safe_header(name) {
                        self.observe_header(name, value);
                    }
                }
            }
        } else if let Some(text) = value.as_str() {
            self.observe_parts(std::iter::once(text));
        }
    }

    fn observe_call(&mut self, call: &LlmCallSummary) {
        // A successful call can also echo credentials from its request URL.
        self.observe_url(&call.provider_url);
        self.observe_url(&call.request_url);
        if let Some(message) = &call.error_message {
            self.observe_text(message);
        }
        if let Some(usage) = &call.usage {
            self.observe_json(usage);
        }
    }

    fn observe_header(&mut self, name: &str, value: &Value) {
        self.header_names.insert(name.to_ascii_lowercase());
        self.add_values(value);
        if name.to_ascii_lowercase().contains("cookie") {
            self.observe_cookie_pairs(value);
        }
    }

    fn observe_cookie_pairs(&mut self, value: &Value) {
        match value {
            Value::String(value) => self.values.extend(value.split(';').filter_map(|pair| {
                pair.split_once('=')
                    .map(|(_, val)| val.trim().trim_matches('"').to_owned())
            })),
            Value::Array(items) => items
                .iter()
                .for_each(|item| self.observe_cookie_pairs(item)),
            _ => {}
        }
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
            self.values.extend(
                url.query_pairs()
                    .filter(|(name, _)| sensitive(name, &self.header_names))
                    .map(|(_, val)| val.into_owned()),
            );
        }
    }

    fn observe_json(&mut self, value: &Value) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    if is_header_block(name) {
                        self.observe_headers(value, false);
                    } else if sensitive(name, &self.header_names) {
                        self.observe_header(name, value);
                    } else {
                        self.observe_json(value);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.observe_json(item)),
            _ => {}
        }
    }

    fn observe_parts<'a>(&mut self, parts: impl Iterator<Item = &'a str>) {
        let joined: String = parts.collect();
        self.observe_text(&joined);
    }

    pub(super) fn observe_text(&mut self, text: &str) {
        for matched in HTTP_URLS.find_iter(text) {
            self.observe_url(matched.as_str());
        }
        if let Ok(value) = serde_json::from_str::<Value>(text) {
            self.observe_json(&value);
            return;
        }
        for line in text.lines() {
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim();
                if name.eq_ignore_ascii_case("data") {
                    if let Ok(value) = serde_json::from_str::<Value>(value.trim()) {
                        self.observe_json(&value);
                    }
                } else if sensitive(name, &self.header_names) {
                    self.observe_header(name, &Value::String(value.trim().to_owned()));
                }
            }
        }
    }
}

fn safe_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept" | "content-type" | "content-length" | "anthropic-version" | "user-agent"
    )
}

fn is_header_block(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "header"
            | "headers"
            | "request_headers"
            | "response_headers"
            | "requestheaders"
            | "responseheaders"
    )
}

fn sensitive(name: &str, names: &HashSet<String>) -> bool {
    let lower = name.to_ascii_lowercase();
    is_sensitive_header(&lower)
        || names.contains(&lower)
        || matches!(
            lower.as_str(),
            "refreshtoken"
                | "idtoken"
                | "sessiontoken"
                | "privatekey"
                | "setcookie"
                | "proxyauthorization"
                | "oauthaccesstoken"
        )
}

fn scrub_json(
    value: &mut Value,
    redactor: &CredentialRedactor,
    names: &HashSet<String>,
    raw: bool,
) {
    match value {
        Value::String(text) => *text = redact_diagnostic_text(text, redactor),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| scrub_json(item, redactor, names, raw)),
        Value::Object(fields) if raw => {
            for (name, mut value) in std::mem::take(fields) {
                if is_header_block(&name) {
                    value = json!({});
                } else if sensitive(&name, names) {
                    value = "[redacted]".into();
                } else {
                    scrub_json(&mut value, redactor, names, true);
                }
                fields.insert(redactor.redact(&name, false), value);
            }
        }
        Value::Object(fields) => {
            for (name, value) in fields {
                // A recorded endpoint may contain opaque userinfo or query
                // parameters whose names aren't recognizable as credentials.
                if matches!(name.as_str(), "provider_url" | "request_url") {
                    if let Some(clean) = value.as_str().and_then(clean_url) {
                        *value = clean.into();
                    }
                }
                scrub_json(value, redactor, names, name == "usage");
            }
        }
        Value::Number(number) if raw && !redactor.ranges(&number.to_string(), false).is_empty() => {
            *value = "[redacted]".into();
        }
        _ => {}
    }
}

static HTTP_URLS: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?i)\bhttps?://[^\s"'<>\\]+"#).expect("static diagnostic URL pattern")
});

fn diagnostic_ranges(text: &str, redactor: &CredentialRedactor) -> Vec<Range<usize>> {
    let mut ranges = redactor.ranges(text, false);
    ranges.extend(HTTP_URLS.find_iter(text).filter_map(|matched| {
        let url = Url::parse(matched.as_str()).ok()?;
        (!url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some())
        .then(|| matched.range())
    }));
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if last.end >= range.start => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

pub(super) fn redact_diagnostic_text(text: &str, redactor: &CredentialRedactor) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for range in diagnostic_ranges(text, redactor) {
        out.push_str(&text[start..range.start]);
        out.push_str("[redacted]");
        start = range.end;
    }
    out.push_str(&text[start..]);
    out
}

fn clean_url(text: &str) -> Option<String> {
    let mut url = Url::parse(text).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        url.set_username("").ok()?;
        url.set_password(None).ok()?;
    }
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

fn readable_text(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.chars()
        .all(|ch| !ch.is_control() || matches!(ch, '\t' | '\n' | '\r'))
        .then_some(text)
}

fn scrub_parts<'a>(parts: impl Iterator<Item = &'a mut String>, redactor: &CredentialRedactor) {
    let parts: Vec<_> = parts.collect();
    let combined: String = parts.iter().map(|part| part.as_str()).collect();
    let mut ranges = diagnostic_ranges(&combined, redactor)
        .into_iter()
        .peekable();
    if ranges.peek().is_none() {
        return;
    }
    // Keep chunk boundaries and offsets, including when a token spans chunks.
    let mut start = 0;
    for part in parts {
        let end = start + part.len();
        let mut position = start;
        let mut out = String::new();
        while let Some(range) = ranges.peek().filter(|range| range.start < end) {
            if range.start >= position {
                out.push_str(&combined[position..range.start]);
                out.push_str("[redacted]");
            }
            position = range.end.min(end);
            if range.end > end {
                break;
            }
            ranges.next();
        }
        out.push_str(&combined[position..end]);
        *part = out;
        start = end;
    }
}
