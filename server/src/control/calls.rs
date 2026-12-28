//! Implements provider call inspection endpoints.
use axum::{
    extract::{Query, State},
    http::header,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;

use crate::{store::LlmCallFilter, Error, Result};

use super::ControlService;

#[derive(Deserialize)]
pub struct CallQuery {
    #[serde(default = "default_limit")]
    pub(super) limit: i64,
    #[serde(default)]
    pub(super) offset: i64,
    pub(super) from_ms: Option<i64>,
    pub(super) to_ms: Option<i64>,
    #[serde(default = "all_statuses")]
    pub(super) status: String,
    pub(super) model: Option<String>,
    pub(super) conversation_id: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) error_kind: Option<String>,
    pub(super) q: Option<String>,
}

impl CallQuery {
    pub(super) fn filter(&self) -> LlmCallFilter<'_> {
        fn trim(value: &Option<String>) -> Option<&str> {
            value
                .as_deref()
                .map(str::trim)
                .filter(|item| !item.is_empty())
        }
        LlmCallFilter {
            time: self.from_ms.unwrap_or(i64::MIN)..=self.to_ms.unwrap_or(i64::MAX),
            status: &self.status,
            model: trim(&self.model),
            conversation_id: trim(&self.conversation_id),
            agent: trim(&self.agent),
            error_kind: trim(&self.error_kind),
            search: trim(&self.q),
        }
    }

    fn validate(&self) -> Result<()> {
        if !matches!(
            self.status.as_str(),
            "all" | "success" | "error" | "interrupted" | "cancelled" | "running" | "failed"
        ) {
            return Err(Error::Config("invalid call status filter".into()));
        }
        if !matches!(self.limit, 1..=500) || self.offset < 0 {
            return Err(Error::Config(
                "call pagination requires a limit of 1–500 and a non-negative offset".into(),
            ));
        }
        if self
            .from_ms
            .zip(self.to_ms)
            .is_some_and(|(from, to)| from > to)
        {
            return Err(Error::Config("from_ms must not exceed to_ms".into()));
        }
        Ok(())
    }
}

pub async fn list(
    State(service): State<ControlService>,
    Query(query): Query<CallQuery>,
) -> Result<impl IntoResponse> {
    query.validate()?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(service.calls(&query).await?),
    ))
}

pub async fn summary(
    State(service): State<ControlService>,
    Query(query): Query<CallQuery>,
) -> Result<impl IntoResponse> {
    query.validate()?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(service.calls_summary(&query).await?),
    ))
}

fn all_statuses() -> String {
    "all".into()
}

fn default_limit() -> i64 {
    100
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, routing::get, Router};
    use tower::ServiceExt;

    #[tokio::test]
    async fn individual_outcomes_and_invalid_time_ranges_are_distinguished() {
        let app =
            Router::new().route(
                "/",
                get(|Query(query): Query<CallQuery>| async move {
                    query.validate().map(|_| query.status)
                }),
            );
        for (query, expected) in [
            ("status=all", 200),
            ("status=success", 200),
            ("status=error", 200),
            ("status=interrupted", 200),
            ("status=cancelled", 200),
            ("status=running", 200),
            ("status=failed", 200),
            ("status=typo", 400),
            ("from_ms=2&to_ms=1", 400),
            ("offset=-1", 400),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("/?{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), expected, "{query}");
        }
    }
}
