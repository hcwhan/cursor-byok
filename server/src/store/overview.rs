//! Aggregates llm_calls (and model_prices for cost) into the desktop overview totals and time series.

use std::collections::BTreeMap;

use chrono::Utc;
use serde::Serialize;
use sqlx::{query::Query, sqlite::SqliteArguments, Row, Sqlite, SqliteConnection};

use crate::{
    model::{CurrencyCost, Overview, OverviewBucket, OverviewGranularity, OverviewMetrics},
    Result,
};

use super::{llm_calls::CALL_DIAGNOSIS, Store, MODEL_TEST_CALL_PREFIX};

const OVERVIEW_DAYS: u64 = 365;
const MAX_RANGE_BUCKETS: i64 = 60;
const MAX_EXPLICIT_BUCKETS: i64 = 1440;
const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Matches the calls page `outputSpeed`: tokens over the time after the first
/// text, so a slow first token does not count against generation speed.
const SPEED_SQL: &str = "CASE WHEN c.output_tokens IS NOT NULL AND c.duration_ms > c.ttft_ms
    THEN c.output_tokens * 1000.0 / (c.duration_ms - c.ttft_ms) END";

/// Non-cached input: Anthropic reports it directly, other protocols
/// include cache traffic inside `input_tokens`.
pub(super) const FRESH_INPUT_SQL: &str = "CASE
    WHEN c.request_type = 'anthropic' THEN MAX(0, COALESCE(c.input_tokens, 0))
    ELSE MAX(0, COALESCE(c.input_tokens, 0)
        - COALESCE(c.cache_read_tokens, 0)
        - COALESCE(c.cache_write_tokens, 0))
 END";

pub(super) fn cost_sql() -> String {
    format!(
        "(({FRESH_INPUT_SQL}) * p.input_per_million
          + COALESCE(c.cache_read_tokens, 0) * COALESCE(p.cache_read_per_million, p.input_per_million)
          + COALESCE(c.cache_write_tokens, 0) * COALESCE(p.cache_write_per_million, p.input_per_million)
          + COALESCE(c.output_tokens, 0) * p.output_per_million) / 1000000.0"
    )
}

// The pricing schema admits exactly two currencies. A filtered sum is NULL
// for an absent currency, unlike a configured price that happens to total zero.
fn overview_cost_columns(cost: &str) -> String {
    format!(
        "SUM({cost}) FILTER (WHERE p.currency = 'CNY') AS cost_cny,
         SUM({cost}) FILTER (WHERE p.currency = 'USD') AS cost_usd"
    )
}

fn overview_costs(row: &sqlx::sqlite::SqliteRow) -> Result<Vec<CurrencyCost>> {
    let mut costs = Vec::new();
    for (currency, column) in [("CNY", "cost_cny"), ("USD", "cost_usd")] {
        if let Some(amount) = row.try_get(column)? {
            costs.push(CurrencyCost {
                currency: currency.into(),
                amount,
            });
        }
    }
    Ok(costs)
}

#[derive(Clone, Copy)]
struct CallFilter<'a> {
    start: Option<i64>,
    end: Option<i64>,
    models: Option<&'a str>,
}

pub fn overview_filter_predicate(has_start: bool, has_end: bool, has_models: bool) -> String {
    let mut sql = String::from("c.call_id NOT LIKE ? || '%'");
    if has_start {
        sql.push_str(" AND c.created_at_ms >= ?");
    }
    if has_end {
        sql.push_str(" AND c.created_at_ms < ?");
    }
    if has_models {
        sql.push_str(" AND c.model_hash IN (SELECT value FROM json_each(?))");
    }
    sql
}

impl CallFilter<'_> {
    fn predicate(self) -> String {
        overview_filter_predicate(
            self.start.is_some(),
            self.end.is_some(),
            self.models.is_some(),
        )
    }
}

impl<'q> CallFilter<'q> {
    fn bind(
        self,
        mut query: Query<'q, Sqlite, SqliteArguments<'q>>,
    ) -> Query<'q, Sqlite, SqliteArguments<'q>> {
        query = query.bind(MODEL_TEST_CALL_PREFIX);
        if let Some(start) = self.start {
            query = query.bind(start);
        }
        if let Some(end) = self.end {
            query = query.bind(end);
        }
        if let Some(models) = self.models {
            query = query.bind(models);
        }
        query
    }
}

#[derive(Default, sqlx::FromRow)]
pub(crate) struct ProviderWindow {
    pub(crate) calls_24h: i64,
    pub(crate) success_rate_24h: Option<f64>,
    pub(crate) p50_ttft_ms_24h: Option<i64>,
    pub(crate) p95_ttft_ms_24h: Option<i64>,
    pub(crate) cache_read_ratio_24h: Option<f64>,
    pub(crate) total_tokens_24h: i64,
}

#[derive(Serialize, sqlx::FromRow)]
pub(crate) struct ErrorSample {
    pub(crate) error_kind: String,
    count: i64,
    pub(crate) sample_call_id: String,
    pub(crate) sample_message: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
pub(crate) struct ActivityWindow {
    running_runs: i64,
    running_calls: i64,
    calls_1h: i64,
    calls_24h: i64,
    error_calls_24h: i64,
    active_conversations_1h: i64,
    #[sqlx(skip)]
    pub(crate) top_errors_24h: Vec<ErrorSample>,
}

impl Store {
    pub(crate) async fn snapshot_provider_window(
        tx: &mut SqliteConnection,
        now: i64,
    ) -> Result<BTreeMap<String, ProviderWindow>> {
        let sql = format!(
            "WITH recent AS MATERIALIZED (
                SELECT model_hash, status, ttft_ms, {FRESH_INPUT_SQL} AS fresh_input,
                    max(COALESCE(cache_read_tokens, 0), 0) AS cache_read,
                    max(COALESCE(cache_write_tokens, 0), 0) AS cache_write,
                    max(COALESCE(output_tokens, 0), 0) AS output,
                    total_tokens,
                    CASE WHEN request_type = 'anthropic'
                        THEN input_tokens IS NOT NULL AND cache_read_tokens IS NOT NULL
                            AND cache_write_tokens IS NOT NULL
                        ELSE cache_read_tokens IS NOT NULL
                    END AS ratio_known
                FROM llm_calls c
                WHERE created_at_ms BETWEEN ?1 AND ?2 AND model_hash IS NOT NULL
                    AND call_id NOT LIKE ?3 || '%'
             ), usage AS (
                SELECT model_hash, COUNT(*) AS calls_24h,
                    SUM(status = 'completed') * 1.0 / NULLIF(SUM(status != 'running'), 0)
                        AS success_rate_24h,
                    CASE WHEN SUM(ratio_known) = COUNT(*)
                        THEN SUM(cache_read) * 1.0 / NULLIF(SUM(fresh_input + cache_read + cache_write), 0)
                    END
                        AS cache_read_ratio_24h,
                    SUM(COALESCE(total_tokens, fresh_input + cache_read + cache_write + output))
                        AS total_tokens_24h
                FROM recent GROUP BY model_hash
             ), latencies AS (
                SELECT model_hash, ttft_ms,
                    ROW_NUMBER() OVER (PARTITION BY model_hash ORDER BY ttft_ms) AS rank,
                    COUNT(*) OVER (PARTITION BY model_hash) AS samples
                FROM recent WHERE ttft_ms IS NOT NULL
             ), percentiles AS (
                SELECT model_hash,
                    MAX(CASE WHEN rank = (samples + 1) / 2 THEN ttft_ms END) AS p50_ttft_ms_24h,
                    MAX(CASE WHEN rank = (samples * 95 + 99) / 100 THEN ttft_ms END) AS p95_ttft_ms_24h
                FROM latencies GROUP BY model_hash
             )
             SELECT usage.model_hash, calls_24h, success_rate_24h, p50_ttft_ms_24h,
                p95_ttft_ms_24h, cache_read_ratio_24h, total_tokens_24h
             FROM usage LEFT JOIN percentiles USING (model_hash)"
        );
        let rows = sqlx::query(&sql)
            .bind(now.saturating_sub(DAY_MS))
            .bind(now)
            .bind(MODEL_TEST_CALL_PREFIX)
            .fetch_all(tx)
            .await?;
        use sqlx::FromRow;
        rows.iter()
            .map(|row| Ok((row.try_get("model_hash")?, ProviderWindow::from_row(row)?)))
            .collect()
    }

    pub(crate) async fn snapshot_activity(
        tx: &mut SqliteConnection,
        now: i64,
    ) -> Result<ActivityWindow> {
        let mut activity = sqlx::query_as::<_, ActivityWindow>(
            "SELECT (SELECT COUNT(*) FROM runs WHERE status = 'running') AS running_runs,
                (SELECT COUNT(*) FROM llm_calls WHERE status = 'running'
                    AND call_id NOT LIKE ?4 || '%') AS running_calls,
                COALESCE(SUM(created_at_ms >= ?3), 0) AS calls_1h,
                COUNT(*) AS calls_24h,
                COALESCE(SUM(status IN ('error', 'failed')), 0) AS error_calls_24h,
                COUNT(DISTINCT CASE WHEN created_at_ms >= ?3 AND conversation_id != ''
                    THEN conversation_id END) AS active_conversations_1h
             FROM llm_calls
             WHERE created_at_ms BETWEEN ?1 AND ?2 AND call_id NOT LIKE ?4 || '%'",
        )
        .bind(now.saturating_sub(DAY_MS))
        .bind(now)
        .bind(now.saturating_sub(HOUR_MS))
        .bind(MODEL_TEST_CALL_PREFIX)
        .fetch_one(&mut *tx)
        .await?;
        let sql = format!(
            "WITH errors AS (
                SELECT call_id, created_at_ms, error_message, {CALL_DIAGNOSIS} AS diagnosis
                FROM llm_calls WHERE created_at_ms BETWEEN ?1 AND ?2
                   AND status IN ('error', 'failed') AND call_id NOT LIKE ?3 || '%'
             ), samples AS (
                SELECT diagnosis AS error_kind,
                    COUNT(*) OVER (PARTITION BY diagnosis) AS count,
                    call_id AS sample_call_id, error_message AS sample_message,
                    ROW_NUMBER() OVER (PARTITION BY diagnosis
                        ORDER BY created_at_ms DESC, call_id DESC) AS rank
                FROM errors
             ), leading AS (
                SELECT error_kind, count, sample_call_id, sample_message FROM samples
                WHERE rank = 1 ORDER BY count DESC, error_kind LIMIT 8
             )
             SELECT leading.error_kind, leading.count, leading.sample_call_id,
                leading.sample_message
             FROM leading
             ORDER BY leading.count DESC, leading.error_kind"
        );
        activity.top_errors_24h = sqlx::query_as(&sql)
            .bind(now.saturating_sub(DAY_MS))
            .bind(now)
            .bind(MODEL_TEST_CALL_PREFIX)
            .fetch_all(tx)
            .await?;
        Ok(activity)
    }

    pub async fn overview(
        &self,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        model_hashes: Option<&str>,
        bucket_ms: Option<i64>,
    ) -> Result<Overview> {
        // Totals, prices and buckets must describe the same set of committed calls.
        let mut snapshot = self.pool.begin().await?;
        let filter = CallFilter {
            start: start_ms,
            end: end_ms,
            models: model_hashes,
        };
        let predicate = filter.predicate();
        let cost_columns = overview_cost_columns(&cost_sql());
        let call_sql = format!(
            "SELECT
                COALESCE(SUM(c.status != 'running'), 0) AS llm_calls,
                COALESCE(SUM(c.status = 'completed'), 0) AS successful_calls,
                COALESCE(SUM(c.status NOT IN ('running', 'completed')), 0) AS failed_calls,
                AVG(CASE WHEN c.status != 'running' THEN c.ttft_ms END) AS avg_ttft_ms,
                AVG(CASE WHEN c.status != 'running' THEN {SPEED_SQL} END) AS output_tokens_per_second,
                COALESCE(SUM({FRESH_INPUT_SQL}), 0) AS input_tokens,
                COALESCE(SUM(COALESCE(c.cache_read_tokens, 0)), 0) AS cache_read_tokens,
                COALESCE(SUM(COALESCE(c.cache_write_tokens, 0)), 0) AS cache_write_tokens,
                COALESCE(SUM(COALESCE(c.output_tokens, 0)), 0) AS output_tokens,
                COUNT(*) FILTER (WHERE p.currency IS NULL) AS unpriced_calls,
                {cost_columns}
             FROM llm_calls c
             LEFT JOIN model_prices p ON p.provider_url = c.provider_url AND p.model_id = c.model_id
             WHERE {predicate}"
        );
        let call_row = filter
            .bind(sqlx::query(&call_sql))
            .fetch_one(&mut *snapshot)
            .await?;

        let input_tokens = non_negative(call_row.try_get("input_tokens")?);
        let cache_read_tokens = non_negative(call_row.try_get("cache_read_tokens")?);
        let cache_write_tokens = non_negative(call_row.try_get("cache_write_tokens")?);
        let output_tokens = non_negative(call_row.try_get("output_tokens")?);
        let prompt_tokens = saturating_sum(&[input_tokens, cache_read_tokens, cache_write_tokens]);

        let metrics = OverviewMetrics {
            llm_calls: call_row.try_get("llm_calls")?,
            successful_calls: call_row.try_get("successful_calls")?,
            failed_calls: call_row.try_get("failed_calls")?,
            token_usage: prompt_tokens.saturating_add(output_tokens),
            prompt_tokens,
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
            costs: overview_costs(&call_row)?,
            unpriced_calls: call_row.try_get("unpriced_calls")?,
            avg_ttft_ms: call_row.try_get("avg_ttft_ms")?,
            output_tokens_per_second: call_row.try_get("output_tokens_per_second")?,
        };

        let (granularity, bucket_ms, series_start_ms, bucket_count) =
            overview_buckets(start_ms, end_ms, bucket_ms);
        let series_from_ms = Some(start_ms.unwrap_or(series_start_ms).max(series_start_ms));
        let filter = CallFilter {
            start: series_from_ms,
            ..filter
        };
        let predicate = filter.predicate();
        // Token totals keep in-flight calls (their usage is already spent); call
        // counts and timings only cover finished calls, like the totals above.
        let series_sql = format!(
            "SELECT
                (c.created_at_ms / {bucket_ms}) * {bucket_ms} AS bucket_start_ms,
                COALESCE(SUM({FRESH_INPUT_SQL}), 0) AS input_tokens,
                COALESCE(SUM(COALESCE(c.cache_read_tokens, 0)), 0) AS cache_read_tokens,
                COALESCE(SUM(COALESCE(c.cache_write_tokens, 0)), 0) AS cache_write_tokens,
                COALESCE(SUM(COALESCE(c.output_tokens, 0)), 0) AS output_tokens,
                COALESCE(SUM(c.status != 'running'), 0) AS calls,
                COALESCE(SUM(c.status NOT IN ('running', 'completed')), 0) AS failed_calls,
                AVG(CASE WHEN c.status != 'running' THEN c.ttft_ms END) AS avg_ttft_ms,
                AVG(CASE WHEN c.status != 'running' THEN {SPEED_SQL} END) AS output_tokens_per_second,
                {cost_columns}
             FROM llm_calls c
             LEFT JOIN model_prices p ON p.provider_url = c.provider_url AND p.model_id = c.model_id
             WHERE {predicate}
             GROUP BY bucket_start_ms"
        );
        let mut recorded = filter
            .bind(sqlx::query(&series_sql))
            .fetch_all(&mut *snapshot)
            .await?
            .into_iter()
            .map(|row| {
                let bucket_start_ms: i64 = row.try_get("bucket_start_ms")?;
                Ok((
                    bucket_start_ms,
                    OverviewBucket {
                        bucket_start_ms,
                        input_tokens: non_negative(row.try_get("input_tokens")?),
                        cache_read_tokens: non_negative(row.try_get("cache_read_tokens")?),
                        cache_write_tokens: non_negative(row.try_get("cache_write_tokens")?),
                        output_tokens: non_negative(row.try_get("output_tokens")?),
                        calls: row.try_get("calls")?,
                        failed_calls: row.try_get("failed_calls")?,
                        avg_ttft_ms: row.try_get("avg_ttft_ms")?,
                        output_tokens_per_second: row.try_get("output_tokens_per_second")?,
                        costs: overview_costs(&row)?,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        snapshot.commit().await?;
        let series = (0..bucket_count)
            .map(|offset| series_start_ms.saturating_add(offset.saturating_mul(bucket_ms)))
            .map(|bucket_start_ms| {
                recorded.remove(&bucket_start_ms).unwrap_or(OverviewBucket {
                    bucket_start_ms,
                    ..OverviewBucket::default()
                })
            })
            .collect();

        Ok(Overview {
            metrics,
            granularity,
            series,
        })
    }
}

fn overview_buckets(
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    requested_bucket_ms: Option<i64>,
) -> (OverviewGranularity, i64, i64, i64) {
    if let (Some(start_ms), Some(end_ms)) = (start_ms, end_ms) {
        let duration_ms = end_ms.saturating_sub(start_ms).max(1);
        let explicit_bucket_ms = requested_bucket_ms.filter(|bucket_ms| *bucket_ms >= MINUTE_MS);
        let bucket_ms = explicit_bucket_ms.unwrap_or({
            if duration_ms <= HOUR_MS {
                MINUTE_MS
            } else if duration_ms <= MAX_RANGE_BUCKETS * HOUR_MS {
                HOUR_MS
            } else {
                DAY_MS
            }
        });
        let granularity = if bucket_ms < HOUR_MS {
            OverviewGranularity::Minute
        } else if bucket_ms < DAY_MS {
            OverviewGranularity::Hour
        } else {
            OverviewGranularity::Day
        };
        let max_buckets = if explicit_bucket_ms.is_some() {
            MAX_EXPLICIT_BUCKETS
        } else {
            MAX_RANGE_BUCKETS
        };
        let last_bucket_ms = end_ms.saturating_sub(1).div_euclid(bucket_ms) * bucket_ms;
        let first_bucket_ms = start_ms.div_euclid(bucket_ms) * bucket_ms;
        let bucket_count =
            ((last_bucket_ms - first_bucket_ms).div_euclid(bucket_ms) + 1).clamp(1, max_buckets);
        let series_start_ms =
            last_bucket_ms.saturating_sub((bucket_count - 1).saturating_mul(bucket_ms));
        return (granularity, bucket_ms, series_start_ms, bucket_count);
    }

    let today_start_ms = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map(|value| value.and_utc().timestamp_millis())
        .unwrap_or(0);
    let series_start_ms = today_start_ms.saturating_sub(
        i64::try_from(OVERVIEW_DAYS - 1)
            .unwrap_or(0)
            .saturating_mul(DAY_MS),
    );
    (
        OverviewGranularity::Day,
        DAY_MS,
        series_start_ms,
        i64::try_from(OVERVIEW_DAYS).unwrap_or(0),
    )
}

fn non_negative(value: i64) -> i64 {
    value.max(0)
}

fn saturating_sum(values: &[i64]) -> i64 {
    values
        .iter()
        .fold(0_i64, |total, value| total.saturating_add(*value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NewLlmCall, ProviderType, Usage};

    async fn record_call(
        store: &Store,
        call_id: &str,
        request_type: ProviderType,
        provider_url: &str,
        model_id: &str,
        usage: Usage,
    ) {
        store
            .start_llm_call(&NewLlmCall {
                call_id: call_id.into(),
                run_id: "run".into(),
                conversation_id: "conversation".into(),
                provider_call_index: 0,
                model_hash: format!("hash-{call_id}"),
                provider_type: request_type,
                provider_url: provider_url.into(),
                request_type,
                request_url: provider_url.into(),
                model_id: model_id.into(),
                display_name: model_id.into(),
                reasoning_effort: None,
                fast: false,
                message_count: 1,
                tool_count: 0,
            })
            .await
            .unwrap();
        store.record_llm_usage(call_id, usage).await.unwrap();
    }

    fn cost(overview: &Overview, currency: &str) -> Option<f64> {
        overview
            .metrics
            .costs
            .iter()
            .find(|cost| cost.currency == currency)
            .map(|cost| cost.amount)
    }

    #[tokio::test]
    async fn overview_cost_sums_per_currency_and_counts_unpriced_calls() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        record_call(
            &store,
            "usd",
            ProviderType::OpenAiChat,
            "https://api.openai.com/v1/chat/completions",
            "gpt-5",
            Usage {
                // OpenAI shape: input_tokens already contains cache traffic.
                input_tokens: Some(1_000_000),
                output_tokens: Some(500_000),
                cache_read_tokens: Some(600_000),
                cache_write_tokens: Some(100_000),
                ..Usage::default()
            },
        )
        .await;
        record_call(
            &store,
            "cny",
            ProviderType::Anthropic,
            "https://api.anthropic.com/v1/messages",
            "claude",
            Usage {
                // Anthropic shape: input_tokens excludes cache traffic.
                input_tokens: Some(200_000),
                output_tokens: Some(50_000),
                cache_read_tokens: Some(800_000),
                cache_write_tokens: None,
                ..Usage::default()
            },
        )
        .await;
        record_call(
            &store,
            "free",
            ProviderType::OpenAiChat,
            "https://api.deepseek.com/v1/chat/completions",
            "deepseek-chat",
            Usage::default(),
        )
        .await;

        store
            .set_model_price(
                "https://api.openai.com/v1/chat/completions",
                "gpt-5",
                2.0,
                10.0,
                Some(1.0),
                None,
                "USD",
            )
            .await
            .unwrap();
        // Cache prices left NULL bill the same as fresh input.
        store
            .set_model_price(
                "https://api.anthropic.com/v1/messages",
                "claude",
                3.0,
                15.0,
                None,
                None,
                "CNY",
            )
            .await
            .unwrap();

        let overview = store.overview(None, None, None, None).await.unwrap();

        // fresh input = 1M - 0.6M - 0.1M = 0.3M @2 + 0.6M @1 + 0.1M @2 + 0.5M @10
        let usd = cost(&overview, "USD").unwrap();
        assert!((usd - 6.4).abs() < 1e-9, "usd cost {usd}");
        // fresh input = 0.2M @3 + 0.8M @3 (NULL cache = input rate) + 0.05M @15
        let cny = cost(&overview, "CNY").unwrap();
        assert!((cny - 3.75).abs() < 1e-9, "cny cost {cny}");
        assert_eq!(overview.metrics.unpriced_calls, 1);
    }

    async fn finish_at(
        store: &Store,
        call_id: &str,
        created_at_ms: i64,
        status: &str,
        ttft_ms: Option<i64>,
        duration_ms: i64,
    ) {
        if let Some(ttft_ms) = ttft_ms {
            store.record_llm_first_text(call_id, ttft_ms).await.unwrap();
        }
        store
            .finish_llm_call(call_id, status, None, duration_ms, None, None)
            .await
            .unwrap();
        sqlx::query("UPDATE llm_calls SET created_at_ms = ? WHERE call_id = ?")
            .bind(created_at_ms)
            .bind(call_id)
            .execute(&store.pool)
            .await
            .unwrap();
    }

    fn output_usage(input: u64, output: u64) -> Usage {
        Usage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..Usage::default()
        }
    }

    #[tokio::test]
    async fn optional_time_bounds_keep_the_inclusive_start_and_exclusive_end() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        for (id, time, input) in [("early", 10, 1), ("middle", 20, 2), ("late", 30, 4)] {
            record_call(
                &store,
                id,
                ProviderType::OpenAiChat,
                "url",
                "m",
                output_usage(input, 0),
            )
            .await;
            finish_at(&store, id, time, "completed", None, 1).await;
        }
        for (start, end, calls, tokens) in [
            (None, None, 3, 7),
            (Some(20), None, 2, 6),
            (None, Some(30), 2, 3),
            (Some(20), Some(30), 1, 2),
        ] {
            let metrics = store
                .overview(start, end, None, None)
                .await
                .unwrap()
                .metrics;
            assert_eq!((metrics.llm_calls, metrics.input_tokens), (calls, tokens));
            let filtered = store
                .overview(start, end, Some(r#"["hash-middle"]"#), None)
                .await
                .unwrap();
            assert_eq!(
                (filtered.metrics.llm_calls, filtered.metrics.input_tokens),
                (1, 2)
            );
        }
    }

    #[tokio::test]
    async fn narrow_time_window_seeks_the_created_index_instead_of_scanning_calls() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        let filter = CallFilter {
            start: Some(20),
            end: Some(30),
            models: None,
        };
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT SUM(c.output_tokens) FROM llm_calls c WHERE {}",
            filter.predicate()
        );
        let rows = filter
            .bind(sqlx::query(&sql))
            .fetch_all(store.pool())
            .await
            .unwrap();
        let plan: Vec<&str> = rows.iter().map(|row| row.get("detail")).collect();
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH c USING INDEX llm_calls_created")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|step| step.contains("SCAN c")), "{plan:?}");
    }

    #[tokio::test]
    async fn a_commit_during_overview_appears_only_in_the_next_response() {
        use sqlx::sqlite::SqlitePoolOptions;
        use tokio::sync::oneshot;

        let directory = crate::store::testing::TempDbDir::new();
        let url = format!(
            "sqlite://{}",
            directory.path().join("snapshot.db").display()
        );
        let writer = Store::connect(&url).await.unwrap();
        writer
            .set_model_price("url", "m", 1.0, 0.0, None, None, "USD")
            .await
            .unwrap();
        record_call(
            &writer,
            "first",
            ProviderType::OpenAiChat,
            "url",
            "m",
            output_usage(1_000_000, 0),
        )
        .await;
        finish_at(&writer, "first", 0, "completed", None, 1).await;

        // Pause the reader on its first actual row, after SQLite has pinned the WAL
        // snapshot. A connection-local view keeps synchronization out of production SQL.
        let (on_row, reading) = oneshot::channel();
        let (committed, resume) = oneshot::channel();
        let pause = parking_lot::Mutex::new(Some((on_row, resume)));
        let options = writer.pool.connect_options().as_ref().clone().collation(
            "pause_at_row",
            move |left, right| {
                if let Some((on_row, resume)) = pause.lock().take() {
                    let _ = on_row.send(());
                    let _ = resume.blocking_recv();
                }
                left.cmp(right)
            },
        );
        let reader = Store {
            pool: SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await
                .unwrap(),
            ..writer.clone()
        };
        sqlx::query("CREATE TEMP VIEW llm_calls AS SELECT call_id, created_at_ms, status, model_hash, model_id, provider_url, request_type, duration_ms, ttft_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens FROM main.llm_calls WHERE call_id COLLATE pause_at_row != ''")
            .execute(reader.pool()).await.unwrap();

        let overview = || reader.overview(Some(0), Some(2 * MINUTE_MS), None, Some(MINUTE_MS));
        let (during, ()) = tokio::join!(overview(), async {
            reading.await.unwrap();
            record_call(
                &writer,
                "second",
                ProviderType::OpenAiChat,
                "url",
                "m",
                output_usage(1_000_000, 0),
            )
            .await;
            finish_at(&writer, "second", MINUTE_MS, "completed", None, 1).await;
            committed.send(()).unwrap();
        });
        for (response, calls) in [(during.unwrap(), 1), (overview().await.unwrap(), 2)] {
            assert_eq!(response.metrics.llm_calls, calls);
            assert_eq!(response.metrics.input_tokens, calls * 1_000_000);
            assert_eq!(cost(&response, "USD"), Some(calls as f64));
            let second = &response.series[1];
            assert_eq!(second.calls, calls - 1);
            assert_eq!(second.input_tokens, (calls - 1) * 1_000_000);
            assert_eq!(
                second.costs.first().map(|c| c.amount),
                (calls == 2).then_some(1.0)
            );
        }
    }

    #[tokio::test]
    async fn each_bucket_reports_calls_failures_latency_speed_and_cost() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        let url = "https://api.openai.com/v1/chat/completions";
        // Aligned to an hour so the two buckets below are exact.
        let start = 472_222 * HOUR_MS;
        for call_id in ["fast", "slow", "broken", "later"] {
            record_call(
                &store,
                call_id,
                ProviderType::OpenAiChat,
                url,
                if call_id == "fast" { "priced" } else { "free" },
                output_usage(1_000_000, if call_id == "later" { 50 } else { 1_000 }),
            )
            .await;
        }
        // 1000 tokens over 1000 ms after the first text = 1000 tok/s.
        finish_at(&store, "fast", start + 1, "completed", Some(200), 1_200).await;
        // 1000 tokens over 2000 ms = 500 tok/s.
        finish_at(&store, "slow", start + 2, "completed", Some(400), 2_400).await;
        finish_at(&store, "broken", start + 3, "failed", None, 50).await;
        // 50 tokens over 500 ms = 100 tok/s, in the next hour.
        finish_at(
            &store,
            "later",
            start + HOUR_MS,
            "completed",
            Some(100),
            600,
        )
        .await;
        store
            .set_model_price(url, "priced", 2.0, 10.0, None, None, "USD")
            .await
            .unwrap();

        let overview = store
            .overview(Some(start), Some(start + 2 * HOUR_MS), None, Some(HOUR_MS))
            .await
            .unwrap();

        let [first, second] = overview.series.as_slice() else {
            panic!("expected two buckets, got {:?}", overview.series);
        };
        assert_eq!((first.calls, first.failed_calls), (3, 1));
        assert_eq!(first.avg_ttft_ms, Some(300.0));
        assert_eq!(first.output_tokens_per_second, Some(750.0));
        // 1M fresh input @2 + 1000 output @10 per million.
        assert_eq!(first.costs.len(), 1);
        assert_eq!(first.costs[0].currency, "USD");
        assert!((first.costs[0].amount - 2.01).abs() < 1e-9);
        assert_eq!((second.calls, second.failed_calls), (1, 0));
        assert_eq!(second.avg_ttft_ms, Some(100.0));
        assert_eq!(second.output_tokens_per_second, Some(100.0));
        assert!(second.costs.is_empty());

        let metrics = &overview.metrics;
        assert!((metrics.avg_ttft_ms.unwrap() - 700.0 / 3.0).abs() < 1e-9);
        assert!((metrics.output_tokens_per_second.unwrap() - 1_600.0 / 3.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn latency_and_speed_are_absent_without_timed_calls() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        record_call(
            &store,
            "running",
            ProviderType::OpenAiChat,
            "https://api.openai.com/v1/chat/completions",
            "gpt-5",
            output_usage(10, 10),
        )
        .await;
        let overview = store.overview(None, None, None, None).await.unwrap();
        assert_eq!(overview.metrics.avg_ttft_ms, None);
        assert_eq!(overview.metrics.output_tokens_per_second, None);
        assert!(overview.series.iter().all(|bucket| bucket.calls == 0));
    }

    /// A connectivity test sends one uncached prompt; counted, it drags the
    /// cache hit rate and token totals of the model it tested.
    #[tokio::test]
    async fn model_connectivity_tests_stay_out_of_the_overview() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        let url = "https://api.anthropic.com/v1/messages";
        let usage = Usage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cache_read_tokens: Some(900),
            ..Usage::default()
        };
        record_call(
            &store,
            "turn",
            ProviderType::Anthropic,
            url,
            "claude",
            usage,
        )
        .await;
        let test_call = format!("{MODEL_TEST_CALL_PREFIX}probe");
        record_call(
            &store,
            &test_call,
            ProviderType::Anthropic,
            url,
            "claude",
            output_usage(5_000, 300),
        )
        .await;
        finish_at(&store, "turn", 1, "completed", Some(100), 500).await;
        finish_at(&store, &test_call, 2, "completed", Some(100), 500).await;

        let metrics = store
            .overview(None, None, None, None)
            .await
            .unwrap()
            .metrics;
        assert_eq!(metrics.llm_calls, 1);
        assert_eq!(metrics.input_tokens, 100);
        assert_eq!(metrics.cache_read_tokens, 900);
        assert_eq!(metrics.output_tokens, 10);
    }

    #[tokio::test]
    async fn overview_cost_is_empty_without_prices() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        record_call(
            &store,
            "a",
            ProviderType::OpenAiChat,
            "https://api.openai.com/v1/chat/completions",
            "gpt-5",
            Usage::default(),
        )
        .await;
        let overview = store.overview(None, None, None, None).await.unwrap();
        assert!(overview.metrics.costs.is_empty());
        assert_eq!(overview.metrics.unpriced_calls, 1);
    }

    #[tokio::test]
    async fn snapshot_cache_ratio_is_unknown_until_required_components_report() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        let url = "https://api.anthropic.com/v1/messages";
        record_call(
            &store,
            "anthropic-partial",
            ProviderType::Anthropic,
            url,
            "model",
            Usage {
                input_tokens: Some(1_000),
                cache_read_tokens: Some(100),
                output_tokens: Some(50),
                ..Default::default()
            },
        )
        .await;
        record_call(
            &store,
            "openai-partial",
            ProviderType::OpenAiChat,
            url,
            "model",
            Usage {
                input_tokens: Some(1_000),
                output_tokens: Some(50),
                ..Default::default()
            },
        )
        .await;
        record_call(
            &store,
            "anthropic-complete",
            ProviderType::Anthropic,
            url,
            "model",
            Usage {
                input_tokens: Some(1_000),
                cache_read_tokens: Some(100),
                cache_write_tokens: Some(0),
                output_tokens: Some(50),
                ..Default::default()
            },
        )
        .await;
        record_call(
            &store,
            "openai-complete",
            ProviderType::OpenAiChat,
            url,
            "model",
            Usage {
                input_tokens: Some(1_000),
                cache_read_tokens: Some(100),
                output_tokens: Some(50),
                ..Default::default()
            },
        )
        .await;
        let mut tx = store.pool().begin().await.unwrap();
        let window = Store::snapshot_provider_window(&mut tx, crate::store::now_ms())
            .await
            .unwrap();
        assert_eq!(
            window
                .get("hash-anthropic-partial")
                .unwrap()
                .cache_read_ratio_24h,
            None
        );
        assert_eq!(
            window
                .get("hash-openai-partial")
                .unwrap()
                .cache_read_ratio_24h,
            None
        );
        assert!(window
            .get("hash-anthropic-complete")
            .unwrap()
            .cache_read_ratio_24h
            .is_some());
        assert!(window
            .get("hash-openai-complete")
            .unwrap()
            .cache_read_ratio_24h
            .is_some());
    }
}
