//! Persists provider call facts, timing, and usage.
use serde::Serialize;
use sqlx::{Row, SqliteConnection};

use crate::{
    model::{CanonicalMessage, CheckpointId, LlmCallSummary, NewLlmCall, Usage},
    Result,
};

use super::{now_ms, overview::cost_sql, Store};

/// Call id prefix of a model connectivity test. A test is not conversation
/// traffic: its one uncached prompt would skew the overview's cache hit rate
/// and token totals, so the overview leaves these calls out.
pub(crate) const MODEL_TEST_CALL_PREFIX: &str = "model-test-";

#[derive(Clone, Debug)]
pub(crate) struct LlmCallFilter<'a> {
    pub(crate) time: std::ops::RangeInclusive<i64>,
    pub(crate) status: &'a str,
    pub(crate) model: Option<&'a str>,
    pub(crate) conversation_id: Option<&'a str>,
    pub(crate) agent: Option<&'a str>,
    pub(crate) error_kind: Option<&'a str>,
    pub(crate) search: Option<&'a str>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CallContextPoint {
    pub created_at_ms: i64,
    pub display_name: String,
    pub read: u64,
    pub input: u64,
    pub write: u64,
    pub total_input: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CallFilterModel {
    pub model_id: String,
    pub display_name: String,
    pub calls: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CallFilterConversation {
    pub conversation_id: String,
    pub calls: u64,
    pub last_created_at_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CallFilterAgent {
    pub value: String,
    pub run_kind: Option<String>,
    pub subagent_kind: Option<String>,
    pub calls: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct LlmCallScopeSummary {
    pub total_calls: u64,
    pub failed_calls: u64,
    pub cache_reported_calls: u64,
    pub cache_hit_calls: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub fresh_input_tokens: u64,
    pub total_input_tokens: u64,
    pub output_tokens: u64,
    pub ttft_p50_ms: Option<f64>,
    pub duration_p50_ms: Option<f64>,
    pub output_speed_p50: Option<f64>,
    pub launched_tool_calls: Option<u64>,
    pub latest_context_tokens: Option<u64>,
    pub peak_context_tokens: Option<u64>,
    pub points_total: u64,
    pub points: Vec<CallContextPoint>,
    pub models: Vec<CallFilterModel>,
    pub conversations: Vec<CallFilterConversation>,
    pub agents: Vec<CallFilterAgent>,
}

// `end_stream_payload_error` formats the upstream END_STREAM payload as
// `{code}: {message}`. The client-cancel frame is `canceled` / `client cancel_action`,
// so a stored official error with exactly that text projects as a cancellation.
const OFFICIAL_CALL_EFFECTIVE_STATUS_SQL: &str = "CASE
    WHEN t.status = 'error' AND t.error_message = 'canceled: client cancel_action'
    THEN 'cancelled' ELSE t.status END";

fn call_candidates_cte() -> String {
    format!(
        "WITH candidates AS (
    SELECT l.call_id, 0 AS official, l.created_at_ms, l.status, l.model_hash, l.model_id,
        l.display_name, l.run_id, l.conversation_id, l.http_status, l.first_event_at_ms,
        l.error_kind, l.error_message, l.request_type, l.input_tokens, l.output_tokens,
        l.cache_read_tokens, l.cache_write_tokens, l.ttft_ms, l.duration_ms,
        json_extract(l.usage_json, '$.context_input_tokens') AS context_input_tokens,
        l.run_kind, l.subagent_kind,
        CASE
            WHEN l.run_kind = 'subagent' THEN 'subagent:' || COALESCE(l.subagent_kind, '')
            ELSE COALESCE(l.run_kind, 'unknown')
        END AS agent_key,
        CASE WHEN r.run_id IS NOT NULL THEN 1 ELSE 0 END AS has_run
    FROM llm_calls l
    LEFT JOIN runs r ON r.run_id = l.run_id
    WHERE l.created_at_ms BETWEEN ?1 AND ?2
    UNION ALL
    SELECT 'cursor:' || t.request_id, 1, t.received_at_ms, {OFFICIAL_CALL_EFFECTIVE_STATUS_SQL}, NULL, COALESCE(t.model_id, 'Cursor'),
        COALESCE(t.model_id, 'Cursor'), t.request_id, COALESCE(t.conversation_id, t.request_id), t.http_status,
        t.first_response_at_ms, 'cursor_official', t.error_message, 'cursor-run-sse',
        NULL, NULL, NULL, NULL, NULL, max(0, t.finished_at_ms - t.received_at_ms), NULL,
        t.run_kind, t.subagent_kind,
        CASE
            WHEN t.run_kind = 'subagent' THEN 'subagent:' || COALESCE(t.subagent_kind, '')
            ELSE COALESCE(t.run_kind, 'unknown')
        END,
        0
    FROM cursor_official_calls t
    WHERE t.received_at_ms BETWEEN ?1 AND ?2
)"
    )
}

const CALL_FILTER_WHERE: &str =
    "WHERE (?3 = 'all' OR status = ?3 OR (?3 = 'success' AND status = 'completed')
       OR (?3 = 'failed' AND status IN ('error', 'failed', 'interrupted', 'cancelled')))
  AND (?4 IS NULL OR ?4 IN (model_hash, model_id) OR display_name = ?4 COLLATE NOCASE)
  AND (?5 IS NULL OR diagnosis = ?5)
  AND (?6 IS NULL OR instr(lower(call_id || char(10) || run_id || char(10) ||
    conversation_id || char(10) || model_id || char(10) || display_name || char(10) ||
    coalesce(error_message, '')), lower(?6)) > 0)
  AND (?7 IS NULL OR conversation_id = ?7)
  AND (?8 IS NULL OR agent_key = ?8 OR (?8 = 'subagent' AND run_kind = 'subagent'))";

const MAX_CONTEXT_POINTS: usize = 200;

pub(crate) fn call_input_parts(
    request_type: &str,
    input_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    context_input_tokens: Option<i64>,
) -> (u64, u64, Option<u64>, Option<u64>) {
    let read = cache_read_tokens.unwrap_or(0).max(0) as u64;
    let write = cache_write_tokens.unwrap_or(0).max(0) as u64;
    let reported = input_tokens.map(|v| v.max(0) as u64);
    let ctx = context_input_tokens.map(|v| v.max(0) as u64);
    let total_input = if request_type == "anthropic" {
        if let (Some(fresh), Some(_), Some(_)) = (reported, cache_read_tokens, cache_write_tokens) {
            Some(fresh.saturating_add(read).saturating_add(write))
        } else {
            None
        }
    } else {
        match ctx.or(reported) {
            Some(base) => Some(base.max(read.saturating_add(write))),
            None if read > 0 || write > 0 => Some(read.saturating_add(write)),
            None => None,
        }
    };
    let fresh = total_input.map(|tot| tot.saturating_sub(read).saturating_sub(write));
    (read, write, fresh, total_input)
}

fn median_f64(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContextUsageAnchor {
    pub(crate) context_input_tokens: u64,
    pub(crate) message_count: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct BufferedLlmChunk {
    pub(crate) seq: i64,
    pub(crate) elapsed_ms: i64,
    pub(crate) byte_count: usize,
}

impl BufferedLlmChunk {
    pub(crate) fn metrics(seq: i64, elapsed_ms: i64, byte_count: usize) -> Self {
        Self {
            seq,
            elapsed_ms,
            byte_count,
        }
    }
}

pub(crate) struct PricedCall {
    pub(crate) call: LlmCallSummary,
    pub(crate) currency: Option<String>,
    pub(crate) estimated_cost: Option<f64>,
}

#[derive(Serialize)]
pub(crate) struct ToolHotspot {
    tool_name: String,
    invocations: i64,
    total_result_bytes: i64,
    avg_duration_ms: Option<f64>,
}

impl Store {
    pub async fn start_llm_call(&self, call: &NewLlmCall) -> Result<()> {
        let _write = self.writes.lock().await;
        let now = now_ms();
        sqlx::query(
            r#"INSERT INTO llm_calls(
                call_id, run_id, conversation_id, provider_call_index, model_hash,
                provider_type, provider_url, request_type, request_url, model_id, display_name,
                reasoning_effort, fast, status,
                run_kind, subagent_kind,
                created_at_ms, request_started_at_ms, queue_ms, message_count, tool_count
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'running',
                (SELECT run_kind FROM runs WHERE run_id = ?),
                (SELECT subagent_kind FROM runs WHERE run_id = ?),
                ?, ?, 0, ?, ?)"#,
        )
        .bind(&call.call_id)
        .bind(&call.run_id)
        .bind(&call.conversation_id)
        .bind(call.provider_call_index)
        .bind(&call.model_hash)
        .bind(call.provider_type.as_str())
        .bind(&call.provider_url)
        .bind(call.request_type.as_str())
        .bind(&call.request_url)
        .bind(&call.model_id)
        .bind(&call.display_name)
        .bind(&call.reasoning_effort)
        .bind(call.fast)
        .bind(&call.run_id)
        .bind(&call.run_id)
        .bind(now)
        .bind(now)
        .bind(call.message_count as i64)
        .bind(call.tool_count as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn record_llm_request(&self, call_id: &str, body: &serde_json::Value) -> Result<()> {
        let body_json = serde_json::to_string(body)?;
        let _write = self.writes.lock().await;
        sqlx::query("UPDATE llm_calls SET request_bytes = ? WHERE call_id = ?")
            .bind(body_json.len() as i64)
            .bind(call_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn record_llm_response_headers(
        &self,
        call_id: &str,
        elapsed_ms: i64,
        http_status: u16,
    ) -> Result<()> {
        let _write = self.writes.lock().await;
        sqlx::query("UPDATE llm_calls SET response_headers_at_ms = ?, ttfb_ms = ?, http_status = ? WHERE call_id = ?")
            .bind(now_ms())
            .bind(elapsed_ms)
            .bind(http_status as i64)
            .bind(call_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn record_llm_chunks(
        &self,
        call_id: &str,
        chunks: &[BufferedLlmChunk],
    ) -> Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        let byte_count = chunks
            .iter()
            .map(|chunk| chunk.byte_count as i64)
            .sum::<i64>();
        let event_count = chunks.len() as i64;
        let mut session = self.write_session().await?;
        let mut transaction = session.begin().await?;
        sqlx::query(
            "UPDATE llm_calls SET first_event_at_ms = COALESCE(first_event_at_ms,
                COALESCE(request_started_at_ms, created_at_ms) + ?),
                response_bytes = response_bytes + ?, stream_event_count = stream_event_count + ?
             WHERE call_id = ?",
        )
        .bind(chunks[0].elapsed_ms.max(0))
        .bind(byte_count)
        .bind(event_count)
        .bind(call_id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        session.committed();
        Ok(())
    }

    pub async fn record_llm_first_valid_response(
        &self,
        call_id: &str,
        elapsed_ms: i64,
    ) -> Result<()> {
        let _write = self.writes.lock().await;
        sqlx::query("UPDATE llm_calls SET first_valid_response_at_ms = COALESCE(first_valid_response_at_ms, ?), ttfr_ms = COALESCE(ttfr_ms, ?) WHERE call_id = ?")
            .bind(now_ms())
            .bind(elapsed_ms)
            .bind(call_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn record_llm_first_text(&self, call_id: &str, elapsed_ms: i64) -> Result<()> {
        let _write = self.writes.lock().await;
        sqlx::query("UPDATE llm_calls SET first_text_at_ms = COALESCE(first_text_at_ms, ?), ttft_ms = COALESCE(ttft_ms, ?) WHERE call_id = ?")
            .bind(now_ms())
            .bind(elapsed_ms)
            .bind(call_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn record_llm_usage(&self, call_id: &str, usage: Usage) -> Result<()> {
        let usage_json = serde_json::to_string(&usage)?;
        let _write = self.writes.lock().await;
        sqlx::query("UPDATE llm_calls SET input_tokens = ?, output_tokens = ?, total_tokens = ?, cache_read_tokens = ?, cache_write_tokens = ?, reasoning_tokens = ?, usage_json = ? WHERE call_id = ?")
            .bind(as_i64(usage.input_tokens))
            .bind(as_i64(usage.output_tokens))
            .bind(as_i64(usage.total_tokens))
            .bind(as_i64(usage.cache_read_tokens))
            .bind(as_i64(usage.cache_write_tokens))
            .bind(as_i64(usage.reasoning_tokens))
            .bind(usage_json)
            .bind(call_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn finish_llm_call(
        &self,
        call_id: &str,
        status: &str,
        finish_reason: Option<&str>,
        elapsed_ms: i64,
        error_kind: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<()> {
        let _write = self.writes.lock().await;
        sqlx::query("UPDATE llm_calls SET status = ?, finish_reason = ?, finished_at_ms = ?, duration_ms = ?, error_kind = ?, error_message = ? WHERE call_id = ? AND status = 'running'")
            .bind(status)
            .bind(finish_reason)
            .bind(now_ms())
            .bind(elapsed_ms)
            .bind(error_kind)
            .bind(error_message)
            .bind(call_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Records the committed input, excluding provider-only instructions and tails.
    pub(crate) async fn record_context_usage_checkpoint(
        &self,
        call_id: &str,
        checkpoint: CheckpointId,
        message_count: usize,
    ) -> Result<()> {
        let _write = self.writes.lock().await;
        sqlx::query(
            "UPDATE llm_calls
             SET usage_json = json_set(usage_json, '$.context_checkpoint_id', ?,
                                      '$.context_message_count', ?)
             WHERE call_id = ? AND json_extract(usage_json, '$.context_input_tokens') > 0",
        )
        .bind(checkpoint.0)
        .bind(message_count as i64)
        .bind(call_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Reuse measurements only when the same route measured a committed prefix.
    pub(crate) async fn latest_context_usage(
        &self,
        conversation_id: &str,
        model_hash: &str,
        request_url: &str,
        current: &[CanonicalMessage],
    ) -> Result<Option<ContextUsageAnchor>> {
        let row = sqlx::query(
            "SELECT json_extract(usage_json, '$.context_input_tokens') AS tokens,
                    json_extract(usage_json, '$.context_message_count') AS message_count,
                    json_extract(usage_json, '$.context_checkpoint_id') AS checkpoint_id
             FROM llm_calls
             WHERE conversation_id = ? AND model_hash = ? AND request_url = ?
               AND call_id NOT LIKE '%:vision'
               AND json_extract(usage_json, '$.context_input_tokens') > 0
               AND json_extract(usage_json, '$.context_message_count') > 0
               AND json_extract(usage_json, '$.context_checkpoint_id') IS NOT NULL
             ORDER BY created_at_ms DESC, rowid DESC
             LIMIT 1",
        )
        .bind(conversation_id)
        .bind(model_hash)
        .bind(request_url)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let prefix = self
            .load_checkpoint_messages(CheckpointId(row.try_get("checkpoint_id")?))
            .await?;
        // Pruning can remove the measured checkpoint; an empty load proves nothing.
        if prefix.is_empty() || !current.starts_with(&prefix) {
            return Ok(None);
        }
        Ok(Some(ContextUsageAnchor {
            context_input_tokens: row.try_get::<i64, _>("tokens")? as u64,
            message_count: row.try_get::<i64, _>("message_count")? as usize,
        }))
    }

    pub(crate) async fn llm_call_page(
        &self,
        (limit, offset): (i64, i64),
        filter: &LlmCallFilter<'_>,
    ) -> Result<Vec<LlmCallSummary>> {
        let candidates = call_candidates_cte();
        let official_fields = official_call_fields();
        let rows = sqlx::query(&format!(
            "{candidates}, diagnosed AS (
                SELECT call_id, official, created_at_ms, status, model_hash, model_id,
                    display_name, run_id, conversation_id, http_status, first_event_at_ms,
                    error_kind, error_message, run_kind, agent_key, {CALL_DIAGNOSIS} AS diagnosis
                FROM candidates
            ), page AS MATERIALIZED (
                SELECT call_id, official, diagnosis FROM diagnosed
                {CALL_FILTER_WHERE}
                ORDER BY created_at_ms DESC, call_id DESC, official DESC
                LIMIT ?9 OFFSET ?10
            )
            {CALL_SUMMARY_FIELDS}, p.diagnosis {CALL_SUMMARY_FROM}
            INNER JOIN page p ON p.official = 0 AND p.call_id = c.call_id
            UNION ALL
            {official_fields}, p.diagnosis FROM page p
            INNER JOIN cursor_official_calls t ON p.official = 1 AND t.request_id = substr(p.call_id, 8)
            ORDER BY created_at_ms DESC, call_id DESC, provider_type DESC"
        ))
        .bind(*filter.time.start())
        .bind(*filter.time.end())
        .bind(filter.status)
        .bind(filter.model)
        .bind(filter.error_kind)
        .bind(filter.search)
        .bind(filter.conversation_id)
        .bind(filter.agent)
        .bind(limit.clamp(1, 500))
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(diagnosed_from_row).collect()
    }

    /// Aggregates cache, latency, context and filter facets across every call matching `filter`.
    pub(crate) async fn llm_call_summary(
        &self,
        filter: &LlmCallFilter<'_>,
    ) -> Result<LlmCallScopeSummary> {
        let mut tx = self.pool.begin().await?;
        let candidates = call_candidates_cte();
        let rows = sqlx::query(&format!(
            "{candidates}, diagnosed AS (
                SELECT call_id, official, created_at_ms, status, model_hash, model_id,
                    display_name, run_id, conversation_id, http_status, first_event_at_ms,
                    error_kind, error_message, request_type, input_tokens, output_tokens,
                    cache_read_tokens, cache_write_tokens, ttft_ms, duration_ms,
                    context_input_tokens, run_kind, agent_key, has_run,
                    {CALL_DIAGNOSIS} AS diagnosis
                FROM candidates
            )
            SELECT created_at_ms, display_name, status, request_type, input_tokens,
                output_tokens, cache_read_tokens, cache_write_tokens, ttft_ms, duration_ms,
                context_input_tokens,
                CASE WHEN official = 0 AND has_run = 1 THEN (
                    SELECT COUNT(*) FROM tool_round_calls tc WHERE tc.model_call_id = diagnosed.call_id
                ) END AS launched_tool_count
            FROM diagnosed
            {CALL_FILTER_WHERE}
            ORDER BY created_at_ms DESC, call_id DESC, official DESC"
        ))
        .bind(*filter.time.start())
        .bind(*filter.time.end())
        .bind(filter.status)
        .bind(filter.model)
        .bind(filter.error_kind)
        .bind(filter.search)
        .bind(filter.conversation_id)
        .bind(filter.agent)
        .fetch_all(&mut *tx)
        .await?;

        let mut total_calls = 0u64;
        let mut failed_calls = 0u64;
        let mut cache_reported_calls = 0u64;
        let mut cache_hit_calls = 0u64;
        let mut cache_read_tokens = 0u64;
        let mut cache_write_tokens = 0u64;
        let mut fresh_input_tokens = 0u64;
        let mut total_input_tokens = 0u64;
        let mut output_tokens = 0u64;
        let mut ttft_values = Vec::new();
        let mut duration_values = Vec::new();
        let mut speed_values = Vec::new();
        let mut launched_tool_calls: Option<u64> = None;
        let mut latest_context_tokens: Option<u64> = None;
        let mut peak_context_tokens: Option<u64> = None;
        let mut points_total = 0u64;
        let mut points = Vec::with_capacity(MAX_CONTEXT_POINTS);

        for row in rows {
            total_calls += 1;
            let created_at_ms: i64 = row.try_get("created_at_ms")?;
            let display_name: String = row.try_get("display_name")?;
            let status: String = row.try_get("status")?;
            let request_type: String = row.try_get("request_type")?;
            let input_tok: Option<i64> = row.try_get("input_tokens")?;
            let output_tok: Option<i64> = row.try_get("output_tokens")?;
            let cache_read_tok: Option<i64> = row.try_get("cache_read_tokens")?;
            let cache_write_tok: Option<i64> = row.try_get("cache_write_tokens")?;
            let ttft_ms: Option<i64> = row.try_get("ttft_ms")?;
            let duration_ms: Option<i64> = row.try_get("duration_ms")?;
            let ctx_input_tok: Option<i64> = row.try_get("context_input_tokens")?;
            let tool_count: Option<i64> = row.try_get("launched_tool_count")?;

            if matches!(
                status.as_str(),
                "failed" | "error" | "interrupted" | "cancelled"
            ) {
                failed_calls += 1;
            }
            if let Some(ttft) = ttft_ms {
                ttft_values.push(ttft as f64);
            }
            if let Some(dur) = duration_ms {
                duration_values.push(dur as f64);
            }
            if status != "running" {
                if let (Some(out), Some(dur), Some(ttft)) = (output_tok, duration_ms, ttft_ms) {
                    if dur > ttft {
                        speed_values.push(out.max(0) as f64 * 1000.0 / (dur - ttft) as f64);
                    }
                }
            }
            if let Some(out) = output_tok {
                output_tokens = output_tokens.saturating_add(out.max(0) as u64);
            }
            if let Some(tools) = tool_count {
                *launched_tool_calls.get_or_insert(0) += tools.max(0) as u64;
            }

            let (read, write, fresh, total_input) = call_input_parts(
                &request_type,
                input_tok,
                cache_read_tok,
                cache_write_tok,
                ctx_input_tok,
            );
            if cache_read_tok.is_some() {
                cache_reported_calls += 1;
                if read > 0 {
                    cache_hit_calls += 1;
                }
                if let Some(tot) = total_input {
                    cache_read_tokens = cache_read_tokens.saturating_add(read);
                    cache_write_tokens = cache_write_tokens.saturating_add(write);
                    fresh_input_tokens = fresh_input_tokens.saturating_add(fresh.unwrap_or(0));
                    total_input_tokens = total_input_tokens.saturating_add(tot);
                }
            }
            if let Some(tot) = total_input {
                points_total += 1;
                if latest_context_tokens.is_none() {
                    latest_context_tokens = Some(tot);
                }
                peak_context_tokens = Some(peak_context_tokens.map_or(tot, |p| p.max(tot)));
                if points.len() < MAX_CONTEXT_POINTS {
                    points.push(CallContextPoint {
                        created_at_ms,
                        display_name,
                        read,
                        input: fresh.unwrap_or(0),
                        write,
                        total_input: tot,
                    });
                }
            }
        }
        points.reverse();

        // Facets span the selected time window so switching model/conversation/agent keeps sibling options visible.
        let model_rows = sqlx::query(&format!(
            "{candidates}
            SELECT model_id, display_name, COUNT(*) AS calls
            FROM candidates
            GROUP BY model_id
            ORDER BY MAX(created_at_ms) DESC
            LIMIT 100"
        ))
        .bind(*filter.time.start())
        .bind(*filter.time.end())
        .fetch_all(&mut *tx)
        .await?;
        let models = model_rows
            .into_iter()
            .map(|row| {
                Ok(CallFilterModel {
                    model_id: row.try_get("model_id")?,
                    display_name: row.try_get("display_name")?,
                    calls: row.try_get::<i64, _>("calls")?.max(0) as u64,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let conv_rows = sqlx::query(&format!(
            "{candidates}
            SELECT conversation_id, COUNT(*) AS calls, MAX(created_at_ms) AS last_created_at_ms
            FROM candidates
            WHERE conversation_id != ''
            GROUP BY conversation_id
            ORDER BY last_created_at_ms DESC
            LIMIT 100"
        ))
        .bind(*filter.time.start())
        .bind(*filter.time.end())
        .fetch_all(&mut *tx)
        .await?;
        let conversations = conv_rows
            .into_iter()
            .map(|row| {
                Ok(CallFilterConversation {
                    conversation_id: row.try_get("conversation_id")?,
                    calls: row.try_get::<i64, _>("calls")?.max(0) as u64,
                    last_created_at_ms: row.try_get("last_created_at_ms")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let agent_rows = sqlx::query(&format!(
            "{candidates}
            SELECT agent_key, run_kind, subagent_kind, COUNT(*) AS calls
            FROM candidates
            GROUP BY agent_key
            ORDER BY calls DESC, agent_key ASC"
        ))
        .bind(*filter.time.start())
        .bind(*filter.time.end())
        .fetch_all(&mut *tx)
        .await?;
        let agents = agent_rows
            .into_iter()
            .map(|row| {
                Ok(CallFilterAgent {
                    value: row.try_get("agent_key")?,
                    run_kind: row.try_get("run_kind")?,
                    subagent_kind: row.try_get("subagent_kind")?,
                    calls: row.try_get::<i64, _>("calls")?.max(0) as u64,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(LlmCallScopeSummary {
            total_calls,
            failed_calls,
            cache_reported_calls,
            cache_hit_calls,
            cache_read_tokens,
            cache_write_tokens,
            fresh_input_tokens,
            total_input_tokens,
            output_tokens,
            ttft_p50_ms: median_f64(ttft_values),
            duration_p50_ms: median_f64(duration_values),
            output_speed_p50: median_f64(speed_values),
            launched_tool_calls,
            latest_context_tokens,
            peak_context_tokens,
            points_total,
            points,
            models,
            conversations,
            agents,
        })
    }

    pub(crate) async fn diagnostic_call(&self, call_id: &str) -> Result<Option<LlmCallSummary>> {
        let official_fields = official_call_fields();
        let (id, source) = if let Some(id) = call_id.strip_prefix("cursor:") {
            (
                id,
                format!(
                    "{official_fields} FROM cursor_official_calls t
                WHERE t.request_id = ?"
                ),
            )
        } else {
            (
                call_id,
                format!("{CALL_SUMMARY_FIELDS} {CALL_SUMMARY_FROM} WHERE c.call_id = ?"),
            )
        };
        sqlx::query(&format!(
            "SELECT call_id, run_id, conversation_id, provider_call_index, model_hash,
                provider_type, provider_url, request_type, request_url, model_id, display_name,
                reasoning_effort, fast, status, finish_reason, created_at_ms,
                request_started_at_ms, response_headers_at_ms, first_event_at_ms, first_text_at_ms,
                first_valid_response_at_ms, finished_at_ms, queue_ms, ttfb_ms, ttft_ms, ttfr_ms,
                duration_ms, input_tokens, output_tokens, total_tokens, cache_read_tokens,
                cache_write_tokens, reasoning_tokens, usage_json, message_count, tool_count,
                launched_tool_count, run_kind, subagent_kind, request_bytes, response_bytes,
                stream_event_count, http_status, error_kind, error_message,
                {CALL_DIAGNOSIS} AS diagnosis
            FROM ({source}) source"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .map(diagnosed_from_row)
        .transpose()
    }

    pub async fn llm_calls(&self, limit: i64) -> Result<Vec<LlmCallSummary>> {
        let rows = sqlx::query(&format!(
            "{CALL_SUMMARY_FIELDS} {CALL_SUMMARY_FROM} ORDER BY c.created_at_ms DESC LIMIT ?"
        ))
        .bind(limit.clamp(1, 500))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(summary_from_row).collect()
    }

    pub async fn llm_call(&self, call_id: &str) -> Result<Option<LlmCallSummary>> {
        sqlx::query(&format!(
            "{CALL_SUMMARY_FIELDS} {CALL_SUMMARY_FROM} WHERE c.call_id = ?"
        ))
        .bind(call_id)
        .fetch_optional(&self.pool)
        .await?
        .map(summary_from_row)
        .transpose()
    }

    pub(crate) async fn conversation_priced_calls(
        tx: &mut SqliteConnection,
        conversation_id: &str,
    ) -> Result<Vec<PricedCall>> {
        let official_fields = official_call_fields();
        let rows = sqlx::query(&format!(
            "{CALL_SUMMARY_FIELDS}, p.currency, {cost} AS estimated_cost {CALL_SUMMARY_FROM}
             LEFT JOIN model_prices p ON p.provider_url = c.provider_url AND p.model_id = c.model_id
             WHERE c.conversation_id = ?1
             UNION ALL
             {official_fields}, NULL, NULL FROM cursor_official_calls t
             WHERE (t.conversation_id = ?1 OR (t.conversation_id IS NULL AND t.request_id = ?1))
             ORDER BY created_at_ms DESC, call_id DESC",
            cost = cost_sql(),
        ))
        .bind(conversation_id)
        .fetch_all(tx)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(PricedCall {
                    currency: row.try_get("currency")?,
                    estimated_cost: row.try_get("estimated_cost")?,
                    call: summary_from_row(row)?,
                })
            })
            .collect()
    }

    pub(crate) async fn conversation_run_ids(
        tx: &mut SqliteConnection,
        conversation_id: &str,
    ) -> Result<Vec<String>> {
        Ok(
            sqlx::query_scalar("SELECT run_id FROM runs WHERE conversation_id = ?")
                .bind(conversation_id)
                .fetch_all(tx)
                .await?,
        )
    }

    pub(crate) async fn conversation_tool_hotspots(
        tx: &mut SqliteConnection,
        conversation_id: &str,
    ) -> Result<Vec<ToolHotspot>> {
        let rows = sqlx::query(
            "SELECT tc.name, COUNT(*) AS invocations,
                    COALESCE(SUM(length(CAST(tc.result_content AS BLOB))), 0) AS result_bytes,
                    AVG(max(tc.completed_at_ms - tr.created_at_ms, 0)) AS elapsed
             FROM runs r
             JOIN tool_rounds tr ON tr.run_id = r.run_id
             JOIN tool_round_calls tc ON tc.round_id = tr.round_id
             WHERE r.conversation_id = ?
             GROUP BY tc.name
             ORDER BY invocations DESC, result_bytes DESC, tc.name",
        )
        .bind(conversation_id)
        .fetch_all(tx)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(ToolHotspot {
                    tool_name: row.try_get("name")?,
                    invocations: row.try_get("invocations")?,
                    total_result_bytes: row.try_get("result_bytes")?,
                    avg_duration_ms: row.try_get("elapsed")?,
                })
            })
            .collect()
    }
}

const CALL_SUMMARY_FIELDS: &str = "SELECT
    c.call_id, c.run_id, c.conversation_id, c.provider_call_index, c.model_hash,
    c.provider_type, c.provider_url, c.request_type, c.request_url, c.model_id, c.display_name,
    c.reasoning_effort, c.fast, c.status, c.finish_reason, c.created_at_ms, c.request_started_at_ms,
    c.response_headers_at_ms, c.first_event_at_ms, c.first_text_at_ms, c.first_valid_response_at_ms,
    c.finished_at_ms, c.queue_ms, c.ttfb_ms, c.ttft_ms, c.ttfr_ms, c.duration_ms, c.input_tokens,
    c.output_tokens, c.total_tokens, c.cache_read_tokens, c.cache_write_tokens, c.reasoning_tokens,
    c.usage_json, c.message_count, c.tool_count, c.request_bytes, c.response_bytes, c.stream_event_count,
    c.http_status, c.error_kind, c.error_message, c.run_kind, c.subagent_kind,
    CASE WHEN r.run_id IS NOT NULL THEN (
        SELECT COUNT(*) FROM tool_round_calls tc CROSS JOIN tool_rounds tr USING (round_id)
        WHERE tc.model_call_id = c.call_id AND tr.run_id = c.run_id
    ) END AS launched_tool_count";
const CALL_SUMMARY_FROM: &str = "FROM llm_calls c LEFT JOIN runs r ON r.run_id = c.run_id";

fn official_call_fields() -> String {
    format!(
        "SELECT
    'cursor:' || t.request_id AS call_id, t.request_id AS run_id,
    coalesce(t.conversation_id, t.request_id) AS conversation_id, 0 AS provider_call_index,
    NULL AS model_hash, 'cursor-official' AS provider_type, 'https://api2.cursor.sh' AS provider_url,
    'cursor-run-sse' AS request_type, 'https://api2.cursor.sh/agent.v1.AgentService/RunSSE' AS request_url,
    coalesce(t.model_id, 'Cursor') AS model_id, coalesce(t.model_id, 'Cursor') AS display_name,
    NULL AS reasoning_effort, NULL AS fast, ({OFFICIAL_CALL_EFFECTIVE_STATUS_SQL}) AS status, NULL AS finish_reason,
    t.received_at_ms AS created_at_ms, t.received_at_ms AS request_started_at_ms,
    t.first_response_at_ms AS response_headers_at_ms, t.first_response_at_ms AS first_event_at_ms,
    NULL AS first_text_at_ms, NULL AS first_valid_response_at_ms, t.finished_at_ms, NULL AS queue_ms,
    max(0, t.first_response_at_ms - t.received_at_ms) AS ttfb_ms,
    NULL AS ttft_ms, NULL AS ttfr_ms, max(0, t.finished_at_ms - t.received_at_ms) AS duration_ms,
    NULL AS input_tokens, NULL AS output_tokens, NULL AS total_tokens,
    NULL AS cache_read_tokens, NULL AS cache_write_tokens, NULL AS reasoning_tokens,
    NULL AS usage_json, 0 AS message_count, 0 AS tool_count, t.request_bytes, t.response_bytes,
    t.response_event_count AS stream_event_count, t.http_status,
    CASE WHEN ({OFFICIAL_CALL_EFFECTIVE_STATUS_SQL}) = 'cancelled'
        THEN 'cancelled' ELSE 'cursor_official' END AS error_kind,
    t.error_message, t.run_kind, t.subagent_kind,
    NULL AS launched_tool_count"
    )
}

// Keep the filter and detail projection in agreement, including historical calls
// written before there were specific categories for provider failures.
pub(super) const CALL_DIAGNOSIS: &str = "CASE
    WHEN status IN ('cancelled', 'interrupted') THEN status
    WHEN status NOT IN ('error', 'failed') THEN NULL
    WHEN http_status IN (401, 403) THEN 'authentication'
    WHEN http_status = 429 THEN 'rate_limit'
    WHEN http_status = 413 OR lower(error_message) LIKE '%context%exceed%'
        OR lower(error_message) LIKE '%maximum context%'
        OR lower(error_message) LIKE '%prompt%too long%' THEN 'context_overflow'
    WHEN lower(error_message) LIKE '%stream idle%'
        OR lower(error_message) LIKE '%stream ended%'
        OR lower(error_message) LIKE '%stream disconnect%'
        OR (first_event_at_ms IS NOT NULL AND lower(error_message) LIKE '%body%error%')
        THEN 'stream_interrupted'
    WHEN lower(error_message) LIKE 'protocol error%'
        OR lower(error_message) LIKE '%invalid sse%'
        OR lower(error_message) LIKE '%decode%' THEN 'protocol'
    WHEN http_status IN (408, 504) OR lower(error_message) LIKE '%timed out%' THEN 'timeout'
    ELSE coalesce(error_kind, 'provider')
END";

fn diagnosed_from_row(row: sqlx::sqlite::SqliteRow) -> Result<LlmCallSummary> {
    let diagnosis = row.try_get("diagnosis")?;
    let mut call = summary_from_row(row)?;
    call.error_kind = diagnosis;
    Ok(call)
}

fn as_i64(value: Option<u64>) -> Option<i64> {
    value.map(|value| value.min(i64::MAX as u64) as i64)
}

fn summary_from_row(row: sqlx::sqlite::SqliteRow) -> Result<LlmCallSummary> {
    let usage = row.try_get::<Option<String>, _>("usage_json")?;
    Ok(LlmCallSummary {
        call_id: row.try_get("call_id")?,
        run_id: row.try_get("run_id")?,
        conversation_id: row.try_get("conversation_id")?,
        provider_call_index: row.try_get("provider_call_index")?,
        model_hash: row.try_get("model_hash")?,
        provider_type: row.try_get("provider_type")?,
        provider_url: row.try_get("provider_url")?,
        request_type: row.try_get("request_type")?,
        request_url: row.try_get("request_url")?,
        model_id: row.try_get("model_id")?,
        display_name: row.try_get("display_name")?,
        reasoning_effort: row.try_get("reasoning_effort")?,
        fast: row.try_get("fast")?,
        status: row.try_get("status")?,
        finish_reason: row.try_get("finish_reason")?,
        created_at_ms: row.try_get("created_at_ms")?,
        request_started_at_ms: row.try_get("request_started_at_ms")?,
        response_headers_at_ms: row.try_get("response_headers_at_ms")?,
        first_event_at_ms: row.try_get("first_event_at_ms")?,
        first_text_at_ms: row.try_get("first_text_at_ms")?,
        first_valid_response_at_ms: row.try_get("first_valid_response_at_ms")?,
        finished_at_ms: row.try_get("finished_at_ms")?,
        queue_ms: row.try_get("queue_ms")?,
        ttfb_ms: row.try_get("ttfb_ms")?,
        ttft_ms: row.try_get("ttft_ms")?,
        ttfr_ms: row.try_get("ttfr_ms")?,
        duration_ms: row.try_get("duration_ms")?,
        input_tokens: row.try_get("input_tokens")?,
        output_tokens: row.try_get("output_tokens")?,
        total_tokens: row.try_get("total_tokens")?,
        cache_read_tokens: row.try_get("cache_read_tokens")?,
        cache_write_tokens: row.try_get("cache_write_tokens")?,
        reasoning_tokens: row.try_get("reasoning_tokens")?,
        usage: usage
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        message_count: row.try_get("message_count")?,
        tool_count: row.try_get("tool_count")?,
        launched_tool_count: row.try_get("launched_tool_count")?,
        run_kind: row.try_get("run_kind")?,
        subagent_kind: row.try_get("subagent_kind")?,
        request_bytes: row.try_get("request_bytes")?,
        response_bytes: row.try_get("response_bytes")?,
        stream_event_count: row.try_get("stream_event_count")?,
        http_status: row.try_get("http_status")?,
        error_kind: row.try_get("error_kind")?,
        error_message: row.try_get("error_message")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProviderType;
    use crate::store::{OfficialCallAgent, OfficialCallStart};

    #[tokio::test]
    async fn filtered_pages_include_older_calls_and_interleave_official_history() {
        let directory = crate::store::testing::TempDbDir::new();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let mut call = NewLlmCall {
            call_id: String::new(),
            run_id: "run".into(),
            conversation_id: "session%literal".into(),
            provider_call_index: 0,
            model_hash: "test-model-hash".into(),
            provider_type: ProviderType::OpenAiChat,
            provider_url: "https://upstream.test/v1/chat/completions".into(),
            request_type: ProviderType::OpenAiChat,
            request_url: "https://upstream.test/v1/chat/completions".into(),
            model_id: "test-model".into(),
            display_name: "Test Model".into(),
            reasoning_effort: None,
            fast: false,
            message_count: 0,
            tool_count: 0,
        };
        for (id, status, message) in [
            ("p-error", "error", Some("Too Many Requests")),
            ("p-interrupted", "interrupted", None),
            ("p-cancelled", "cancelled", None),
            ("p-success", "completed", None),
            ("p-running", "running", None),
        ] {
            call.call_id = id.into();
            store.start_llm_call(&call).await.unwrap();
            if id == "p-error" {
                store.record_llm_response_headers(id, 2, 429).await.unwrap();
            }
            if status != "running" {
                store
                    .finish_llm_call(id, status, None, 4, message.map(|_| "provider"), message)
                    .await
                    .unwrap();
            }
        }
        sqlx::query("UPDATE llm_calls SET created_at_ms = 100 WHERE call_id LIKE 'p-%'")
            .execute(&store.pool)
            .await
            .unwrap();
        let official_attempt = 1;
        store
            .start_official_call(
                "official",
                official_attempt,
                None,
                Some("test-model"),
                OfficialCallAgent::new(Some("root"), None),
                0,
            )
            .await
            .unwrap();
        store
            .finish_official_call(
                "official",
                official_attempt,
                Some("upstream unavailable"),
                0,
                0,
            )
            .await
            .unwrap();
        sqlx::query(
            "UPDATE cursor_official_calls SET received_at_ms = 100 WHERE request_id = 'official'",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        call.model_id = "recent-model".into();
        for i in 0..501 {
            call.call_id = format!("recent-{i:03}");
            store.start_llm_call(&call).await.unwrap();
        }

        let ids = |rows: Vec<LlmCallSummary>| {
            rows.into_iter()
                .map(|call| call.call_id)
                .collect::<Vec<_>>()
        };
        let filter = |time, status, model, error_kind, search| LlmCallFilter {
            time,
            status,
            model,
            conversation_id: None,
            agent: None,
            error_kind,
            search,
        };
        assert_eq!(
            ids(store
                .llm_call_page(
                    (6, 501),
                    &filter(i64::MIN..=i64::MAX, "all", None, None, None)
                )
                .await
                .unwrap()),
            [
                "p-success",
                "p-running",
                "p-interrupted",
                "p-error",
                "p-cancelled",
                "cursor:official"
            ]
        );
        let failed_filter = filter(100..=100, "failed", Some("test-model"), None, None);
        assert_eq!(
            ids(store.llm_call_page((2, 0), &failed_filter).await.unwrap()),
            ["p-interrupted", "p-error"]
        );
        assert_eq!(
            ids(store.llm_call_page((2, 2), &failed_filter).await.unwrap()),
            ["p-cancelled", "cursor:official"]
        );
        assert_eq!(
            ids(store
                .llm_call_page(
                    (2, 0),
                    &filter(100..=100, "success", Some("Test Model"), None, None)
                )
                .await
                .unwrap()),
            ["p-success"]
        );
        assert_eq!(
            ids(store
                .llm_call_page(
                    (2, 0),
                    &filter(
                        100..=100,
                        "error",
                        Some("test-model-hash"),
                        Some("rate_limit"),
                        Some("%literal")
                    )
                )
                .await
                .unwrap()),
            ["p-error"]
        );
        assert!(store
            .llm_call_page((2, 0), &filter(101..=101, "all", None, None, None))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn context_usage_requires_the_same_history_prefix_and_execution_path() {
        use crate::model::{CanonicalMessage, ConversationId, Origin, Role};
        let directory = crate::store::testing::TempDbDir::new();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let conversation = ConversationId::new("conversation");
        let message = |id: &str| CanonicalMessage::text(id, Role::User, Origin::User, id);
        let prefix = [message("first")];
        let checkpoint = store
            .import_checkpoint(&conversation, &prefix)
            .await
            .unwrap();

        for (call_id, model, url, tokens) in [
            ("proxy", "selected", "https://gateway.test", 900_000),
            ("native", "selected", "https://gateway.test/agent", 374_000),
            ("other-model", "other", "https://gateway.test", 800_000),
            ("sibling", "selected", "https://gateway.test", 0),
            ("vision:vision", "selected", "https://gateway.test", 12_000),
        ] {
            store
                .start_llm_call(&NewLlmCall {
                    call_id: call_id.into(),
                    run_id: "run".into(),
                    conversation_id: conversation.to_string(),
                    provider_call_index: 0,
                    model_hash: model.into(),
                    provider_type: ProviderType::OpenAiChat,
                    provider_url: url.into(),
                    request_type: ProviderType::OpenAiChat,
                    request_url: url.into(),
                    model_id: model.into(),
                    display_name: model.into(),
                    reasoning_effort: None,
                    fast: false,
                    message_count: 2,
                    tool_count: 0,
                })
                .await
                .unwrap();
            store
                .record_llm_usage(
                    call_id,
                    Usage {
                        context_input_tokens: Some(tokens),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            store
                .record_context_usage_checkpoint(call_id, checkpoint, 1)
                .await
                .unwrap();
        }

        let extended = [message("first"), message("next")];
        let anchor = store
            .latest_context_usage(
                conversation.as_str(),
                "selected",
                "https://gateway.test",
                &extended,
            )
            .await
            .unwrap();
        assert_eq!(
            anchor,
            Some(ContextUsageAnchor {
                context_input_tokens: 900_000,
                message_count: 1,
            })
        );
        for (url, history) in [
            ("https://gateway.test", &[message("different branch")][..]),
            ("https://other.test", &extended[..]),
        ] {
            assert_eq!(
                store
                    .latest_context_usage(conversation.as_str(), "selected", url, history,)
                    .await
                    .unwrap(),
                None
            );
        }
    }

    #[tokio::test]
    async fn call_summary_aggregates_beyond_one_page_and_keeps_fresh_input_separate() {
        let store = Store::connect("sqlite::memory:").await.unwrap();
        for idx in 0..55i64 {
            let conv = if idx < 40 { "conv-a" } else { "conv-b" };
            let is_model_a = idx % 2 == 0;
            let call_id = format!("call-{idx:03}");
            store
                .start_llm_call(&NewLlmCall {
                    call_id: call_id.clone(),
                    run_id: format!("run-{idx:03}"),
                    conversation_id: conv.into(),
                    provider_call_index: 0,
                    model_hash: if is_model_a { "m-a" } else { "m-b" }.into(),
                    provider_type: ProviderType::OpenAiChat,
                    provider_url: "https://api.openai.com".into(),
                    request_type: ProviderType::OpenAiChat,
                    request_url: "https://example.invalid".into(),
                    model_id: if is_model_a { "model-a" } else { "model-b" }.into(),
                    display_name: if is_model_a { "Model A" } else { "Model B" }.into(),
                    reasoning_effort: None,
                    fast: false,
                    message_count: 1,
                    tool_count: 0,
                })
                .await
                .unwrap();
            let usage = Usage {
                input_tokens: Some(40_000),
                context_input_tokens: Some(40_000),
                cache_read_tokens: Some(30_000),
                cache_write_tokens: None,
                output_tokens: Some(200),
                ..Default::default()
            };
            store.record_llm_usage(&call_id, usage).await.unwrap();
            store
                .finish_llm_call(&call_id, "completed", Some("stop"), 1_000, None, None)
                .await
                .unwrap();
        }

        let all = store
            .llm_call_summary(&LlmCallFilter {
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
        assert_eq!(all.total_calls, 55, "must summarize all 55 rows, not 50");
        assert!(
            all.cache_read_tokens <= all.total_input_tokens,
            "cache read ({}) must never exceed total input ({})",
            all.cache_read_tokens,
            all.total_input_tokens
        );
        assert_eq!(all.models.len(), 2);
        assert_eq!(all.conversations.len(), 2);

        let conv_b = store
            .llm_call_summary(&LlmCallFilter {
                time: i64::MIN..=i64::MAX,
                status: "all",
                model: Some("model-a"),
                conversation_id: Some("conv-b"),
                agent: None,
                error_kind: None,
                search: None,
            })
            .await
            .unwrap();
        // conv-b has idx 40..55 (15 rows); even indices are 40,42,44,46,48,50,52,54 -> 8 rows of model-a.
        assert_eq!(conv_b.total_calls, 8);
        assert_eq!(conv_b.cache_read_tokens, 8 * 30_000);
        assert_eq!(conv_b.fresh_input_tokens, 8 * 10_000);
        assert_eq!(conv_b.total_input_tokens, 8 * 40_000);
        // Facets still list both conversations so the user can switch back.
        assert_eq!(conv_b.conversations.len(), 2);
    }

    #[tokio::test]
    async fn official_summary_feeds_queries_cost_flame_counts_and_clear() {
        let store = Store::connect("sqlite::memory:").await.unwrap();
        store
            .start_official_call_at(OfficialCallStart {
                request_id: "official-query",
                attempt: 7,
                conversation_id: Some("conv-cost"),
                model_id: Some("model-official"),
                agent: OfficialCallAgent::new(Some("subagent"), Some("reviewer")),
                request_bytes: 12,
                received_at_ms: 1_000,
            })
            .await
            .unwrap();
        store
            .start_official_call_response_at("official-query", 7, 200, 1_050)
            .await
            .unwrap();
        store
            .finish_official_call_at("official-query", 7, None, 34, 2, 1_300)
            .await
            .unwrap();

        let summary = store
            .llm_call_summary(&LlmCallFilter {
                time: 1_000..=1_300,
                status: "all",
                model: None,
                conversation_id: Some("conv-cost"),
                agent: None,
                error_kind: None,
                search: None,
            })
            .await
            .unwrap();
        assert_eq!(summary.total_calls, 1);
        assert_eq!(summary.failed_calls, 0);
        assert_eq!(summary.duration_p50_ms, Some(300.0));
        assert_eq!(summary.agents.len(), 1);
        assert_eq!(summary.agents[0].value, "subagent:reviewer");
        assert_eq!(summary.agents[0].subagent_kind.as_deref(), Some("reviewer"));

        let mut tx = store.pool().begin().await.unwrap();
        let priced = Store::conversation_priced_calls(&mut tx, "conv-cost")
            .await
            .unwrap();
        assert_eq!(priced.len(), 1);
        assert_eq!(priced[0].call.call_id, "cursor:official-query");
        assert_eq!(priced[0].call.status, "completed");
        assert_eq!(priced[0].call.request_bytes, Some(12));
        assert_eq!(priced[0].call.response_bytes, 34);
        tx.commit().await.unwrap();

        let flame = store
            .diagnostic_call("cursor:official-query")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(flame.call_id, "cursor:official-query");
        assert_eq!(flame.status, "completed");
        assert_eq!(flame.provider_type, "cursor-official");
        assert_eq!(flame.run_kind.as_deref(), Some("subagent"));
        assert_eq!(flame.subagent_kind.as_deref(), Some("reviewer"));
        assert_eq!(flame.http_status, Some(200));
        assert_eq!(flame.ttfb_ms, Some(50));
        assert_eq!(flame.duration_ms, Some(300));
        assert_eq!(flame.stream_event_count, 2);
        assert_eq!(flame.error_kind, None);

        let storage = store.statistics_storage().await.unwrap();
        assert_eq!(storage.call_count, 1);
        let cleared = store.clear_all_statistics_storage().await.unwrap();
        assert_eq!(cleared.call_count, 0);
    }

    fn client_cancel_filter<'a>(status: &'a str, error_kind: Option<&'a str>) -> LlmCallFilter<'a> {
        LlmCallFilter {
            time: 100..=120,
            status,
            model: None,
            conversation_id: None,
            agent: None,
            error_kind,
            search: None,
        }
    }

    #[tokio::test]
    async fn official_client_cancel_projects_as_cancelled() {
        let store = Store::connect("sqlite::memory:").await.unwrap();
        for (request_id, message) in [
            ("official-cancel", "canceled: client cancel_action"),
            ("official-aborted", "canceled: [aborted] Error"),
            (
                "official-dropped",
                "response stream dropped before completion",
            ),
        ] {
            store
                .start_official_call_at(OfficialCallStart {
                    request_id,
                    attempt: 1,
                    conversation_id: Some("conv-cancel"),
                    model_id: Some("model-official"),
                    agent: OfficialCallAgent::new(Some("root"), None),
                    request_bytes: 0,
                    received_at_ms: 100,
                })
                .await
                .unwrap();
            store
                .start_official_call_response_at(request_id, 1, 200, 110)
                .await
                .unwrap();
            store
                .finish_official_call_at(request_id, 1, Some(message), 0, 1, 120)
                .await
                .unwrap();
        }

        let detail = store
            .diagnostic_call("cursor:official-cancel")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail.status, "cancelled");
        assert_eq!(detail.error_kind.as_deref(), Some("cancelled"));
        assert_eq!(
            detail.error_message.as_deref(),
            Some("canceled: client cancel_action")
        );
        assert_eq!(detail.http_status, Some(200));

        let aborted = store
            .diagnostic_call("cursor:official-aborted")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(aborted.status, "error");
        assert_eq!(aborted.error_kind.as_deref(), Some("cursor_official"));

        let all = store
            .llm_call_page((10, 0), &client_cancel_filter("all", None))
            .await
            .unwrap();
        let page_cancel = all
            .iter()
            .find(|call| call.call_id == "cursor:official-cancel")
            .unwrap();
        assert_eq!(page_cancel.status, "cancelled");
        assert_eq!(page_cancel.error_kind.as_deref(), Some("cancelled"));
        assert_eq!(
            page_cancel.error_message.as_deref(),
            Some("canceled: client cancel_action")
        );
        assert_eq!(page_cancel.http_status, Some(200));

        let ids = |rows: Vec<LlmCallSummary>| {
            rows.into_iter()
                .map(|call| call.call_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(store
                .llm_call_page((10, 0), &client_cancel_filter("cancelled", None))
                .await
                .unwrap()),
            ["cursor:official-cancel"]
        );
        assert_eq!(
            ids(store
                .llm_call_page((10, 0), &client_cancel_filter("error", None))
                .await
                .unwrap()),
            ["cursor:official-dropped", "cursor:official-aborted"]
        );
        let failed = ids(store
            .llm_call_page((10, 0), &client_cancel_filter("failed", None))
            .await
            .unwrap());
        assert_eq!(failed.len(), 3);
        assert!(failed.contains(&"cursor:official-cancel".to_owned()));
        assert_eq!(
            ids(store
                .llm_call_page((10, 0), &client_cancel_filter("all", Some("cancelled")))
                .await
                .unwrap()),
            ["cursor:official-cancel"]
        );
        assert_eq!(
            ids(store
                .llm_call_page(
                    (10, 0),
                    &client_cancel_filter("all", Some("cursor_official"))
                )
                .await
                .unwrap()),
            ["cursor:official-dropped", "cursor:official-aborted"]
        );

        let summary = store
            .llm_call_summary(&client_cancel_filter("all", None))
            .await
            .unwrap();
        assert_eq!((summary.total_calls, summary.failed_calls), (3, 3));

        let mut tx = store.pool().begin().await.unwrap();
        let priced = Store::conversation_priced_calls(&mut tx, "conv-cancel")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let priced_cancel = priced
            .iter()
            .find(|item| item.call.call_id == "cursor:official-cancel")
            .unwrap();
        assert_eq!(priced_cancel.call.status, "cancelled");
        assert_eq!(priced_cancel.call.error_kind.as_deref(), Some("cancelled"));
        let priced_aborted = priced
            .iter()
            .find(|item| item.call.call_id == "cursor:official-aborted")
            .unwrap();
        assert_eq!(priced_aborted.call.status, "error");
        assert_eq!(
            priced_aborted.call.error_kind.as_deref(),
            Some("cursor_official")
        );

        let stored = crate::store::testing::official_summary(&store, "official-cancel").await;
        assert_eq!(stored.status, "error");
        assert_eq!(
            stored.error_message.as_deref(),
            Some("canceled: client cancel_action")
        );
    }

    #[tokio::test]
    async fn agent_bucket_filters_cover_root_subagent_and_unknown_history() {
        let store = Store::connect("sqlite::memory:").await.unwrap();
        let new_call = |call_id: &str, run_id: &str| NewLlmCall {
            call_id: call_id.into(),
            run_id: run_id.into(),
            conversation_id: "conv-agent".into(),
            provider_call_index: 0,
            model_hash: "model-hash".into(),
            provider_type: ProviderType::OpenAiChat,
            provider_url: "https://upstream.test/v1/chat/completions".into(),
            request_type: ProviderType::OpenAiChat,
            request_url: "https://upstream.test/v1/chat/completions".into(),
            model_id: "test-model".into(),
            display_name: "Test Model".into(),
            reasoning_effort: None,
            fast: false,
            message_count: 0,
            tool_count: 0,
        };
        for (call_id, run_id) in [
            ("root-call", "root-run"),
            ("subagent-call", "cleaned-subagent-run"),
            ("legacy-call", "missing-run"),
        ] {
            store
                .start_llm_call(&new_call(call_id, run_id))
                .await
                .unwrap();
        }
        sqlx::query("UPDATE llm_calls SET run_kind = 'root' WHERE call_id = 'root-call'")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE llm_calls SET run_kind = 'subagent', subagent_kind = 'reviewer'
             WHERE call_id = 'subagent-call'",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        store
            .start_official_call_at(OfficialCallStart {
                request_id: "official-null",
                attempt: 1,
                conversation_id: Some("conv-agent"),
                model_id: Some("official-model"),
                agent: OfficialCallAgent::new(None, None),
                request_bytes: 0,
                received_at_ms: 1,
            })
            .await
            .unwrap();

        for (agent, expected) in [
            (Some("root"), vec!["root-call"]),
            (Some("subagent"), vec!["subagent-call"]),
            (Some("unknown"), vec!["cursor:official-null", "legacy-call"]),
        ] {
            let filter = LlmCallFilter {
                time: i64::MIN..=i64::MAX,
                status: "all",
                model: None,
                conversation_id: None,
                agent,
                error_kind: None,
                search: None,
            };
            let mut actual: Vec<String> = store
                .llm_call_page((10, 0), &filter)
                .await
                .unwrap()
                .into_iter()
                .map(|call| call.call_id)
                .collect();
            actual.sort();
            let mut expected: Vec<String> = expected.into_iter().map(str::to_owned).collect();
            expected.sort();
            assert_eq!(actual, expected, "agent page {agent:?}");
            let summary = store.llm_call_summary(&filter).await.unwrap();
            assert_eq!(
                summary.total_calls,
                expected.len() as u64,
                "agent summary {agent:?}"
            );
        }
    }
}
