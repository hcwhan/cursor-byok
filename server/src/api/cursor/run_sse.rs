//! Subscribes Cursor RunSSE clients to replayable Transport output.
use axum::{
    body::Body,
    http::{header, HeaderValue, Response, StatusCode},
};
use bytes::{Bytes, BytesMut};
use std::convert::Infallible;
use tokio_stream::StreamExt;

use crate::{
    cursor::{
        protocol::connect::END_STREAM_FLAG,
        transport::{OutputSubscription, TransportHandle, TransportRegistry},
    },
    store::OfficialCallWrite,
    Result,
};

pub async fn stream(registry: &TransportRegistry, request_id: &str) -> Result<Response<Body>> {
    let handle = registry.get_or_create(request_id).await?;
    let receiver = handle.subscribe();
    let body_stream = local_body_stream(receiver, handle);
    let mut response = Response::new(Body::from_stream(body_stream));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
        .headers_mut()
        .insert("connect-protocol-version", HeaderValue::from_static("1"));
    Ok(response)
}

fn local_body_stream(
    mut receiver: OutputSubscription,
    handle: TransportHandle,
) -> impl tokio_stream::Stream<Item = std::result::Result<Bytes, Infallible>> {
    async_stream::stream! {
        let mut guard = LocalRunGuard::new(handle);
        while let Some(chunk) = receiver.recv().await {
            let terminal = is_end_stream_frame(&chunk);
            if terminal {
                guard.complete();
            }
            yield Ok::<Bytes, Infallible>(chunk);
            if terminal {
                return;
            }
        }
        guard.complete();
    }
}

fn is_end_stream_frame(frame: &Bytes) -> bool {
    frame
        .first()
        .is_some_and(|flags| flags & END_STREAM_FLAG != 0)
}

fn end_stream_payload_error(payload: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<serde_json::Value>(payload).ok()?;
    let error = value.get("error")?;
    let code = error.get("code").and_then(serde_json::Value::as_str);
    let message = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .filter(|message| !message.is_empty());
    Some(match (code, message) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(code), None) => code.to_string(),
        (None, Some(message)) => message.to_string(),
        (None, None) => error.to_string(),
    })
}

struct LocalRunGuard {
    handle: TransportHandle,
    completed: bool,
}

impl LocalRunGuard {
    fn new(handle: TransportHandle) -> Self {
        Self {
            handle,
            completed: false,
        }
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for LocalRunGuard {
    fn drop(&mut self) {
        if !self.completed {
            let handle = self.handle.clone();
            tokio::spawn(async move {
                handle.disconnect().await;
            });
        }
    }
}

pub async fn upstream(
    registry: TransportRegistry,
    request_id: String,
    generation: u64,
    response: Response<Body>,
) -> Response<Body> {
    let (parts, body) = response.into_parts();
    let http_error = (!parts.status.is_success())
        .then(|| format!("upstream returned HTTP {}", parts.status.as_u16()));
    let summary = OfficialCallSummary::new(
        registry.clone(),
        request_id.clone(),
        generation as i64,
        http_error.clone(),
    );
    summary.record_response(parts.status.as_u16());
    let guard = UpstreamRunGuard {
        registry,
        request_id,
        generation,
    };
    let stream = async_stream::stream! {
        let _guard = guard;
        let mut body = body.into_data_stream();
        let mut summary = Some(summary);
        let mut pending = BytesMut::new();
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(chunk) => {
                    if let Some(summary) = summary.as_mut() {
                        summary.record(&chunk);
                    }
                    if http_error.is_none() && summary.is_some() {
                        pending.extend_from_slice(&chunk);
                        while pending.len() >= 5 {
                            let flags = pending[0];
                            let length = u32::from_be_bytes([
                                pending[1], pending[2], pending[3], pending[4],
                            ]) as usize;
                            if pending.len() < 5 + length {
                                break;
                            }
                            let frame = pending.split_to(5 + length);
                            if flags & END_STREAM_FLAG != 0 {
                                if let Some(message) = end_stream_payload_error(&frame[5..]) {
                                    if let Some(summary) = summary.take() {
                                        summary.finish(Some(message));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    yield Ok::<Bytes, axum::Error>(chunk);
                }
                Err(error) => {
                    if let Some(summary) = summary.take() {
                        summary.finish(http_error.clone().or_else(|| Some(error.to_string())));
                    }
                    yield Err(error);
                    return;
                }
            }
        }
        if let Some(summary) = summary.take() {
            summary.finish(http_error);
        }
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

struct UpstreamRunGuard {
    registry: TransportRegistry,
    request_id: String,
    generation: u64,
}

impl Drop for UpstreamRunGuard {
    fn drop(&mut self) {
        self.registry
            .finish_upstream(self.request_id.clone(), self.generation);
    }
}

struct OfficialCallSummary {
    registry: TransportRegistry,
    request_id: String,
    attempt: i64,
    response_bytes: i64,
    response_events: i64,
    finished: bool,
    drop_error: Option<String>,
}

impl OfficialCallSummary {
    fn new(
        registry: TransportRegistry,
        request_id: String,
        attempt: i64,
        drop_error: Option<String>,
    ) -> Self {
        Self {
            registry,
            request_id,
            attempt,
            response_bytes: 0,
            response_events: 0,
            finished: false,
            drop_error,
        }
    }

    fn record_response(&self, status: u16) {
        self.registry
            .enqueue_official_call(OfficialCallWrite::Response {
                request_id: self.request_id.clone(),
                attempt: self.attempt,
                http_status: status,
                at_ms: crate::store::now_ms(),
            });
    }

    fn record(&mut self, chunk: &Bytes) {
        self.response_bytes = self
            .response_bytes
            .saturating_add(chunk.len().min(i64::MAX as usize) as i64);
        self.response_events = self.response_events.saturating_add(1);
    }

    fn finish(mut self, error: Option<String>) {
        self.registry
            .enqueue_official_call(OfficialCallWrite::Finish {
                request_id: self.request_id.clone(),
                attempt: self.attempt,
                error_message: error,
                response_bytes: self.response_bytes,
                response_event_count: self.response_events,
                at_ms: crate::store::now_ms(),
            });
        self.finished = true;
    }
}

impl Drop for OfficialCallSummary {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let error = self
            .drop_error
            .clone()
            .unwrap_or_else(|| "response stream dropped before completion".to_owned());
        self.registry
            .enqueue_official_call(OfficialCallWrite::Finish {
                request_id: self.request_id.clone(),
                attempt: self.attempt,
                error_message: Some(error),
                response_bytes: self.response_bytes,
                response_event_count: self.response_events,
                at_ms: crate::store::now_ms(),
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::protocol::connect::{
        encode_error_end_stream, ConnectCode, ConnectStreamError,
    };
    use crate::store::{
        testing::{official_summary, temp_store},
        OfficialCallAgent, Store,
    };
    use std::sync::Arc;

    struct NoProvider;

    impl crate::provider::Provider for NoProvider {
        fn stream(
            &self,
            _: crate::model::ModelInvocation,
            _: tokio_util::sync::CancellationToken,
        ) -> crate::provider::ProviderStream {
            panic!("summary tests do not start inference")
        }
    }

    async fn registry() -> (crate::store::testing::TempDbDir, Store, TransportRegistry) {
        let (directory, store) = temp_store().await;
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(NoProvider),
            crate::cursor::prompting::PromptCompiler::new(
                crate::cursor::prompting::PromptAssets::embedded().unwrap(),
            ),
        );
        (directory, store, registry)
    }

    #[tokio::test]
    async fn upstream_summary_records_chunk_counts_and_dropped_stream() {
        let (_directory, store, registry) = registry().await;
        store
            .start_official_call(
                "done",
                5,
                None,
                Some("model"),
                OfficialCallAgent::new(Some("root"), None),
                0,
            )
            .await
            .unwrap();
        let body = Body::from_stream(futures_util::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"ab")),
            Ok(Bytes::from_static(b"c")),
        ]));
        let response = upstream(
            registry.clone(),
            "done".into(),
            5,
            Response::builder()
                .status(StatusCode::OK)
                .body(body)
                .unwrap(),
        )
        .await;
        axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        registry.flush_official_calls().await;
        let row = official_summary(&store, "done").await;
        assert_eq!(row.status, "completed");
        assert_eq!(row.attempt_id, 5);
        assert_eq!(row.response_bytes, 3);
        assert_eq!(row.response_event_count, 2);
        assert_eq!(row.http_status, Some(200));

        store
            .start_official_call(
                "dropped",
                6,
                None,
                Some("model"),
                OfficialCallAgent::new(Some("root"), None),
                0,
            )
            .await
            .unwrap();
        let response = upstream(
            registry.clone(),
            "dropped".into(),
            6,
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from("xyz"))
                .unwrap(),
        )
        .await;
        drop(response);
        registry.flush_official_calls().await;
        let row = official_summary(&store, "dropped").await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.error_message.as_deref(),
            Some("response stream dropped before completion")
        );
    }

    #[tokio::test]
    async fn upstream_summary_keeps_http_error_over_body_error() {
        let (_directory, store, registry) = registry().await;
        store
            .start_official_call(
                "failed",
                7,
                None,
                Some("model"),
                OfficialCallAgent::new(Some("root"), None),
                0,
            )
            .await
            .unwrap();
        let body = Body::from_stream(futures_util::stream::iter(vec![
            Err::<Bytes, std::io::Error>(std::io::Error::other("body failed")),
        ]));
        let response = upstream(
            registry.clone(),
            "failed".into(),
            7,
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(body)
                .unwrap(),
        )
        .await;
        let _ = axum::body::to_bytes(response.into_body(), 1024).await;
        let row = crate::store::testing::wait_for_official_summary(&store, "failed").await;
        assert_eq!(row.status, "error");
        assert_eq!(row.http_status, Some(502));
        assert_eq!(
            row.error_message.as_deref(),
            Some("upstream returned HTTP 502")
        );
    }

    #[tokio::test]
    async fn official_summary_redacts_credential_patterns_in_error_text() {
        let (_directory, store, registry) = registry().await;
        store
            .start_official_call(
                "secret-error",
                8,
                None,
                Some("model"),
                OfficialCallAgent::new(Some("root"), None),
                0,
            )
            .await
            .unwrap();
        let summary = OfficialCallSummary::new(registry.clone(), "secret-error".into(), 8, None);
        summary.finish(Some("upstream Bearer fixture-token".into()));
        registry.flush_official_calls().await;
        let row = official_summary(&store, "secret-error").await;
        assert_eq!(row.error_message.as_deref(), Some("upstream [redacted]"));
    }

    #[test]
    fn end_stream_payload_error_formats_client_cancel_text() {
        assert_eq!(
            end_stream_payload_error(
                br#"{"error":{"code":"canceled","message":"client cancel_action"}}"#
            )
            .as_deref(),
            Some("canceled: client cancel_action")
        );
    }

    #[tokio::test]
    async fn upstream_summary_records_client_cancel_frame_text() {
        let (_directory, store, registry) = registry().await;
        store
            .start_official_call(
                "client-cancel",
                9,
                None,
                Some("model"),
                OfficialCallAgent::new(Some("root"), None),
                0,
            )
            .await
            .unwrap();
        let frame = encode_error_end_stream(&ConnectStreamError {
            code: ConnectCode::Canceled,
            message: "client cancel_action".into(),
            details: Vec::new(),
        })
        .unwrap();
        let response = upstream(
            registry.clone(),
            "client-cancel".into(),
            9,
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from(frame))
                .unwrap(),
        )
        .await;
        let _ = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        registry.flush_official_calls().await;
        let row = official_summary(&store, "client-cancel").await;
        assert_eq!(row.status, "error");
        assert_eq!(row.http_status, Some(200));
        assert_eq!(
            row.error_message.as_deref(),
            Some("canceled: client cancel_action")
        );
    }
}
