//! Defines the provider interface and exports provider implementations.
macro_rules! http_provider {
    ($name:ident) => {
        pub struct $name {
            client: reqwest::Client,
            config: std::sync::Arc<crate::config::ProviderConfig>,
            recorder: Option<super::CallRecorder>,
        }

        impl $name {
            pub fn new(client: reqwest::Client, config: crate::config::ProviderConfig) -> Self {
                Self {
                    client,
                    config: std::sync::Arc::new(config),
                    recorder: None,
                }
            }

            pub fn with_recorder(mut self, recorder: Option<super::CallRecorder>) -> Self {
                self.recorder = recorder;
                self
            }
        }
    };
}

pub mod acp;
mod anthropic;
mod attempt;
mod compat;
mod event;
pub mod fault;
pub(crate) mod images;
pub(crate) mod magpie;
mod normalize;
mod openai_chat;
mod openai_responses;
pub(crate) mod pi;
mod recorder;
mod request_template;
mod router;

use std::pin::Pin;

use futures_util::Stream;
use tokio_util::sync::CancellationToken;

use crate::{model::ModelInvocation, Result};

pub use anthropic::AnthropicProvider;
pub use event::*;
pub use openai_chat::OpenAiChatProvider;
pub use openai_responses::OpenAiResponsesProvider;
pub use recorder::CallRecorder;
pub(crate) use router::custom_headers;

pub(crate) fn native_usage(
    kind: crate::model::ProviderType,
    value: &serde_json::Value,
) -> crate::model::Usage {
    match kind {
        crate::model::ProviderType::OpenAiChat => openai_chat::openai_usage(value),
        crate::model::ProviderType::OpenAiResponses => openai_responses::responses_usage(value),
        crate::model::ProviderType::Anthropic => anthropic::anthropic_usage(value),
        crate::model::ProviderType::Plugin => {
            unreachable!("plugin calls have no native HTTP protocol")
        }
        crate::model::ProviderType::Acp => {
            unreachable!("ACP calls have no native HTTP protocol")
        }
    }
}
pub use router::{build as build_provider, ProviderRouter};

pub type ProviderStream = Pin<Box<dyn Stream<Item = Result<ModelEvent>> + Send>>;

pub trait Provider: Send + Sync {
    fn stream(
        &self,
        invocation: ModelInvocation,
        cancellation: CancellationToken,
    ) -> ProviderStream;
}

/// Record and send one request. Retry decisions remain with the adapter that understands the dialect.
async fn send_json(
    kind: crate::config::ProviderKind,
    client: &reqwest::Client,
    config: &crate::config::ProviderConfig,
    body: &serde_json::Value,
    cancel: &CancellationToken,
    recorder: Option<&CallRecorder>,
) -> Result<attempt::Attempt> {
    use crate::config::ProviderKind;
    let (label, defaults): (_, &[(&str, &str)]) = match kind {
        ProviderKind::OpenAiChat => ("OpenAI Chat", &[("content-type", "application/json")]),
        ProviderKind::OpenAiResponses => {
            ("OpenAI Responses", &[("content-type", "application/json")])
        }
        ProviderKind::Anthropic => (
            "Anthropic",
            &[
                ("content-type", "application/json"),
                ("anthropic-version", "2023-06-01"),
            ],
        ),
    };
    if let Some(recorder) = recorder {
        let headers = if recorder.detailed() {
            recorder::recorded_headers(config, defaults)
        } else {
            serde_json::Value::Null
        };
        recorder.request(headers, body).await?;
    }
    attempt::send_once(
        label,
        || {
            let post = client.post(&config.request_url);
            let post = match kind {
                ProviderKind::Anthropic => post
                    .header("x-api-key", &config.api_key)
                    .header("anthropic-version", "2023-06-01"),
                _ => post.bearer_auth(&config.api_key),
            };
            post.headers(config.custom_headers.clone()).json(body)
        },
        cancel,
        recorder,
    )
    .await
}

fn sse_events<'a>(
    label: &'static str,
    response: reqwest::Response,
    recorder: Option<&'a CallRecorder>,
) -> impl Stream<Item = Result<eventsource_stream::Event>> + 'a {
    use eventsource_stream::Eventsource;
    use futures_util::StreamExt;
    let chunks = async_stream::try_stream! {
        let mut source = response.bytes_stream();
        while let Some(chunk) = source.next().await {
            let mut chunk = chunk?;
            if let Some(recorder) = recorder {
                recorder.response_bytes(&chunk).await?;
            }
            // The SSE parser copies its remaining buffer after each line. Feed bounded
            // views of dense reads without splitting a long line or inventing wire chunks.
            const WINDOW: usize = 1024;
            while chunk.len() > WINDOW {
                let Some(n) = chunk[WINDOW..].iter().position(|b| matches!(b, b'\n' | b'\r')) else { break };
                yield chunk.split_to(WINDOW + n + 1);
            }
            if !chunk.is_empty() { yield chunk; }
        }
    };
    chunks
        .eventsource()
        .map(move |event| event.map_err(|e| map_sse_error(label, e)))
}

fn event_json(label: &str, data: &str) -> Result<serde_json::Value> {
    let value = serde_json::from_str(data)?;
    match provider_event_error(label, &value) {
        Some(error) => Err(error),
        None => Ok(value),
    }
}

fn map_sse_error(
    label: &str,
    error: eventsource_stream::EventStreamError<crate::Error>,
) -> crate::Error {
    match error {
        eventsource_stream::EventStreamError::Transport(error) => error,
        eventsource_stream::EventStreamError::Utf8(error) => {
            crate::Error::Provider(format!("{label} SSE UTF-8 error: {error}"))
        }
        eventsource_stream::EventStreamError::Parser(error) => {
            crate::Error::Provider(format!("{label} SSE parse error: {error}"))
        }
    }
}

fn provider_event_error(label: &str, value: &serde_json::Value) -> Option<crate::Error> {
    let kind = value.get("type").and_then(serde_json::Value::as_str);
    let direct_error = value.get("error").filter(|error| !error.is_null());
    if !matches!(kind, Some("error" | "response.failed")) && direct_error.is_none() {
        return None;
    }

    let message = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            value
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            value
                .pointer("/response/error/message")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| direct_error.and_then(serde_json::Value::as_str))
        .or_else(|| {
            value
                .pointer("/response/error")
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("provider returned an error event without a message");

    Some(crate::Error::Provider(format!("{label} error: {message}")))
}

fn merge_extra_params(body: &mut serde_json::Value, extra: &serde_json::Value) -> Result<()> {
    let extra = extra
        .as_object()
        .ok_or_else(|| crate::Error::Config("model extra params must be an object".into()))?;
    let body = body
        .as_object_mut()
        .ok_or_else(|| crate::Error::Provider("provider request body must be an object".into()))?;
    for (name, value) in extra {
        if matches!(
            name.as_str(),
            "model"
                | "stream"
                | "messages"
                | "input"
                | "tools"
                | "system"
                | "instructions"
                | "prompt_cache_key"
        ) {
            return Err(crate::Error::Config(format!(
                "model extra params cannot replace {name}"
            )));
        }
        body.insert(name.clone(), value.clone());
    }
    Ok(())
}

fn apply_body_allowlist(
    body: &mut serde_json::Value,
    allowed: Option<&std::collections::HashSet<String>>,
) -> Result<()> {
    let Some(allowed) = allowed else {
        return Ok(());
    };
    body.as_object_mut()
        .ok_or_else(|| crate::Error::Provider("provider request body must be an object".into()))?
        .retain(|name, _| allowed.contains(name));
    Ok(())
}

/// Pins a conversation to the machine that holds its prefix. The key is the
/// conversation's own, because a shared one mixes unrelated histories upstream.
fn apply_openai_prompt_cache_key(
    body: &mut serde_json::Value,
    model_id: &str,
    conversation_id: &str,
) -> Result<()> {
    if !model_id.to_ascii_lowercase().contains("gpt") {
        return Ok(());
    }
    body.as_object_mut()
        .ok_or_else(|| crate::Error::Provider("provider request body must be an object".into()))?
        .insert(
            "prompt_cache_key".into(),
            serde_json::Value::String(conversation_id.into()),
        );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{config::ProviderKind, model::ModelSpec};
    use futures_util::TryStreamExt;
    use serde_json::{json, Value};

    /// Exercises both sides of the adapter: the HTTP body and the append-only event stream.
    async fn exchange(
        kind: ProviderKind,
        model: ModelSpec,
        conversation_id: &str,
        frames: &[Value],
    ) -> (Value, Vec<ModelEvent>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut sse: String = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect();
        sse.push_str("data: [DONE]\n\n");
        let app =
            axum::Router::new().fallback(move |axum::Json(body): axum::Json<Value>| async move {
                tx.send(body).await.unwrap();
                ([("content-type", "text/event-stream")], sse)
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = crate::config::ProviderConfig {
            kind: kind.clone(),
            request_url: format!("http://{}/", listener.local_addr().unwrap()),
            api_key: "test".into(),
            custom_headers: Default::default(),
            max_output_tokens: Some(2048),
            request_timeout: std::time::Duration::from_secs(2),
            allowed_body_fields: None,
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let provider: Box<dyn Provider> = match kind {
            crate::config::ProviderKind::OpenAiChat => {
                Box::new(OpenAiChatProvider::new(client, config))
            }
            crate::config::ProviderKind::OpenAiResponses => {
                Box::new(OpenAiResponsesProvider::new(client, config))
            }
            crate::config::ProviderKind::Anthropic => unreachable!("no OpenAI cache key"),
        };
        let stream = provider.stream(
            ModelInvocation {
                call_id: "call".into(),
                run_id: "run".into(),
                conversation_id: conversation_id.into(),
                provider_call_index: 0,
                request: crate::model::ModelRequest {
                    prompt: crate::model::PromptSpec {
                        instructions: "system".into(),
                        tools: Vec::new(),
                    },
                    model,
                    history: Vec::new(),
                },
            },
            CancellationToken::new(),
        );
        let events = stream.try_collect().await.unwrap();
        let body = rx.try_recv().unwrap();
        server.abort();
        (body, events)
    }

    async fn sent_body(kind: ProviderKind, model_id: &str, conversation_id: &str) -> Value {
        exchange(
            kind,
            ModelSpec::new(model_id),
            conversation_id,
            &[json!({"type":"response.completed"})],
        )
        .await
        .0
    }

    #[tokio::test]
    async fn chat_sends_exactly_one_output_limit_in_the_models_dialect() {
        for (id, extra, field, expected) in [
            ("gpt-5", json!({}), "max_completion_tokens", 900),
            ("gpt-5.1-mini", json!({}), "max_completion_tokens", 900),
            ("openai/o3-mini", json!({}), "max_completion_tokens", 900),
            ("o1-preview", json!({}), "max_completion_tokens", 900),
            ("o4-mini", json!({}), "max_completion_tokens", 900),
            ("deepseek-chat", json!({}), "max_tokens", 900),
            ("vendor/o3-distill", json!({}), "max_tokens", 900),
            ("o30", json!({}), "max_tokens", 900),
            ("gpt-5", json!({"max_tokens":77}), "max_tokens", 77),
            (
                "deepseek-chat",
                json!({"max_completion_tokens":88}),
                "max_completion_tokens",
                88,
            ),
        ] {
            let mut model = ModelSpec::new(id);
            model.max_output_tokens = Some(900);
            model.extra_params = extra;
            let (body, _) = exchange(ProviderKind::OpenAiChat, model, "session", &[]).await;
            let other = if field == "max_tokens" {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            assert_eq!(body[field], expected, "{id}: {body}");
            assert!(
                body.get(other).is_none(),
                "{id}: conflicting output limits: {body}"
            );
        }
        let body = sent_body(ProviderKind::OpenAiChat, "qwen", "session").await;
        assert_eq!(
            body["max_tokens"], 2048,
            "route default must use the same dialect"
        );
    }

    fn choice(delta: Value, finish: Option<&str>) -> Value {
        json!({"choices":[{"delta":delta,"finish_reason":finish}]})
    }

    async fn chat_events(frames: &[Value]) -> Vec<ModelEvent> {
        exchange(
            ProviderKind::OpenAiChat,
            ModelSpec::new("gateway"),
            "s",
            frames,
        )
        .await
        .1
    }

    fn visible_text(events: &[ModelEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::TextDelta(delta) => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn chat_strips_split_markers_but_flushes_unclosed_text_at_eof() {
        let chunks = [
            "<｜begin▁of▁sentence｜>正文<",
            "｜end▁of",
            "▁sentence｜>",
            "<｜DSML｜invoke name=\"x\">",
            "段落</｜DSML｜invoke>",
            " <html> 1 < 2 <｜abc",
        ];
        let mut frames = vec![choice(json!({"reasoning_content":"<｜kept｜>"}), None)];
        frames.extend(chunks.map(|s| choice(json!({"content":s}), None)));
        let events = chat_events(&frames).await;
        assert_eq!(visible_text(&events), "正文段落 <html> 1 < 2 <｜abc");
        assert!(events.contains(&ModelEvent::ThinkingDelta("<｜kept｜>".into())));
    }

    #[tokio::test]
    async fn an_oversize_unclosed_marker_is_treated_as_literal_text() {
        let literal = format!("<｜{}", "a".repeat(16 * 1024));
        let events = chat_events(&[
            choice(json!({"content":literal}), None),
            choice(json!({"content":"｜>ok<｜end▁of▁sentence｜>"}), None),
        ])
        .await;
        assert_eq!(visible_text(&events), format!("{literal}｜>ok"));
        assert!(
            events.iter().any(
                |e| matches!(e, ModelEvent::TextDelta(text) if text.contains(&"a".repeat(8192)))
            ),
            "an unterminated marker must not accumulate indefinitely"
        );
    }

    #[tokio::test]
    async fn responses_reconciles_raw_snapshots_without_reintroducing_markers() {
        let snapshot = "a<｜end▁of▁sentence｜>b<｜open";
        let (_, events) = exchange(ProviderKind::OpenAiResponses, ModelSpec::new("gateway"), "s", &[
            json!({"type":"response.output_text.delta","delta":"a<｜"}),
            json!({"type":"response.output_text.delta","delta":"end▁of▁sentence"}),
            json!({"type":"response.output_text.done","text":snapshot}),
            json!({"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":snapshot}]}}),
            json!({"type":"response.completed"}),
        ]).await;
        assert_eq!(visible_text(&events), "ab<｜open");
        assert_eq!(
            events.iter().filter(|e| **e == ModelEvent::TextEnd).count(),
            1
        );
    }

    fn tool(index: usize, arguments: Value) -> Value {
        choice(
            json!({"tool_calls":[{"index":index,"id":format!("t{index}"),"function":{"name":"read","arguments":arguments}}]}),
            None,
        )
    }

    #[tokio::test]
    async fn chat_tool_arguments_form_one_json_object_per_call_even_with_mixed_fragments() {
        let events = chat_events(&[
            tool(0, json!({"path":"a"})),
            tool(1, json!("")),
            tool(2, json!("{\"dir\":{\"name\":\"first\"}}")),
            tool(1, json!({"dir":{"name":"old","keep":1},"ids":[1]})),
            tool(2, json!({"dir":{"other":true}})),
            tool(1, json!({"dir":{"name":"new"},"ids":[2],"explicit":null})),
            tool(2, json!("{\"dir\":")),
            tool(2, json!("{\"last\":true}}")),
            tool(3, json!("{\"literal\":\"<｜keep")),
            tool(3, json!("｜>\"}")),
            tool(4, json!({"a": 1})),
            tool(4, json!("{\"b\":2}")),
            tool(4, json!("{\"c\":")),
            tool(4, json!({"d": 4})),
            tool(4, json!("3}")),
            tool(5, json!("{")),
            tool(5, json!({"parallel":true})),
            tool(5, json!("\"continued\":1}")),
            tool(6, json!("{\"q\":")),
            tool(6, json!({"q":42})),
        ])
        .await;
        for (index, expected) in [
            json!({"path":"a"}),
            json!({"dir":{"name":"new","keep":1},"ids":[2],"explicit":null}),
            json!({"dir":{"name":"first","other":true,"last":true}}),
            json!({"literal":"<｜keep｜>"}),
            json!({"a":1,"b":2,"c":3,"d":4}),
            json!({"parallel":true,"continued":1}),
            json!({"q":42}),
        ]
        .into_iter()
        .enumerate()
        {
            let wire: String = events
                .iter()
                .filter_map(|e| match e {
                    ModelEvent::ToolCallArgumentsDelta { index: i, delta } if *i == index => {
                        Some(delta.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                serde_json::from_str::<Value>(&wire).ok(),
                Some(expected),
                "tool {index}: {wire}"
            );
        }
    }

    #[tokio::test]
    async fn chat_finish_uses_all_emitted_calls_but_never_overrides_an_abnormal_stop() {
        let stop = |reason| choice(json!({}), Some(reason));
        let call = tool(0, json!("{}"));
        for (frames, expected) in [
            (vec![stop("stop")], FinishReason::Stop),
            (vec![stop("stop"), call.clone()], FinishReason::ToolUse),
            (vec![call.clone(), stop("stop")], FinishReason::ToolUse),
            (
                vec![call.clone(), stop("length"), stop("content_filter")],
                FinishReason::Length,
            ),
            (
                vec![
                    tool(0, json!({"path":"x"})),
                    tool(0, json!("{\"truncated\":")),
                    stop("length"),
                ],
                FinishReason::Length,
            ),
            (vec![call.clone()], FinishReason::ToolUse),
            (
                vec![stop("length"), call.clone(), stop("stop")],
                FinishReason::Length,
            ),
            (
                vec![call, stop("content_filter"), stop("tool_calls")],
                FinishReason::Stop,
            ),
        ] {
            let events = chat_events(&frames).await;
            assert_eq!(
                events.last(),
                Some(&ModelEvent::Done(expected)),
                "{frames:?}"
            );
        }
    }

    /// OpenAI routes a request to the machine that cached its key. One key for
    /// every conversation spreads them over machines that hold other histories.
    #[tokio::test]
    async fn each_conversation_keeps_its_own_openai_cache_key() {
        for kind in [
            crate::config::ProviderKind::OpenAiChat,
            crate::config::ProviderKind::OpenAiResponses,
        ] {
            let first = sent_body(kind.clone(), "gpt-6.2-sol", "conversation-a").await;
            let next = sent_body(kind.clone(), "gpt-6.2-sol", "conversation-a").await;
            let other = sent_body(kind.clone(), "gpt-6.2-sol", "conversation-b").await;
            assert_eq!(first["prompt_cache_key"], "conversation-a");
            assert_eq!(next["prompt_cache_key"], first["prompt_cache_key"]);
            assert_eq!(other["prompt_cache_key"], "conversation-b");

            // Other vendors reject the field, so it stays off their requests.
            let vendor = sent_body(kind, "deepseek-flash", "conversation-a").await;
            assert!(vendor.get("prompt_cache_key").is_none());
        }
    }

    #[tokio::test]
    async fn dense_multiline_events_keep_utf8_crlf_and_last_event_id_across_network_chunks() {
        let long = "界".repeat(700);
        let wire = format!(
            ":{}\r\nid: 7\r\nevent: text\r\ndata: {long}\r\ndata: tail\r\n\r\ndata: [DONE]\r\n\r\n",
            "x".repeat(1500)
        );
        let cr = wire.find('\r').unwrap() + 1;
        let mid_character = wire.find('界').unwrap() + 1;
        let raw = bytes::Bytes::from(wire);
        let pieces = [
            raw.slice(..cr),
            raw.slice(cr..mid_character),
            raw.slice(mid_character..),
        ];
        let body = reqwest::Body::wrap_stream(futures_util::stream::iter(
            pieces.map(Ok::<_, std::io::Error>),
        ));
        let response = reqwest::Response::from(axum::http::Response::new(body));
        let events: Vec<_> = sse_events("fixture", response, None)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((&*events[0].event, &*events[0].id), ("text", "7"));
        assert_eq!(events[0].data, format!("{long}\ntail"));
        assert_eq!(
            (&*events[1].event, &*events[1].id, &*events[1].data),
            ("message", "7", "[DONE]")
        );
    }

    #[test]
    fn sse_transport_errors_are_not_relabelled_as_parse_errors() {
        let error = map_sse_error(
            "test provider",
            eventsource_stream::EventStreamError::Transport(crate::Error::Provider(
                "connection closed".into(),
            )),
        );

        let crate::Error::Provider(message) = error else {
            panic!("transport error category must be preserved");
        };
        assert_eq!(message, "connection closed");
    }

    #[test]
    fn provider_error_events_extract_flat_and_nested_messages() {
        assert_provider_error(
            "OpenAI Responses",
            serde_json::json!({
                "type": "error",
                "message": "Internal error during token generation"
            }),
            "OpenAI Responses error: Internal error during token generation",
        );
        assert_provider_error(
            "OpenAI Chat",
            serde_json::json!({
                "error": {"message": "quota exceeded", "type": "server_error"}
            }),
            "OpenAI Chat error: quota exceeded",
        );
        assert_provider_error(
            "Anthropic",
            serde_json::json!({
                "type": "error",
                "error": {"type": "overloaded_error", "message": "Overloaded"}
            }),
            "Anthropic error: Overloaded",
        );
        assert_provider_error(
            "OpenAI Responses",
            serde_json::json!({
                "type": "response.failed",
                "response": {"error": {"message": "generation failed"}}
            }),
            "OpenAI Responses error: generation failed",
        );
    }

    #[test]
    fn successful_provider_events_are_not_errors() {
        assert!(provider_event_error(
            "OpenAI Responses",
            &serde_json::json!({"type": "response.completed", "error": null})
        )
        .is_none());
    }

    fn assert_provider_error(label: &str, value: serde_json::Value, expected: &str) {
        let Some(crate::Error::Provider(message)) = provider_event_error(label, &value) else {
            panic!("expected provider error");
        };
        assert_eq!(message, expected);
    }
}
