//! Routes model requests to configured built-in providers.
use std::{sync::Arc, time::Duration};

use async_stream::try_stream;
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{ProviderConfig, ProviderKind},
    model::{
        request_error_redactor, ErrorTextRedactor, ModelInvocation, ModelLatency, NewLlmCall,
        ProviderType,
    },
    run::{is_context_overflow, is_exhausted_quota, is_rejected_request},
    store::Store,
    Error, Result,
};

use super::{
    normalize::NormalizedProvider, AnthropicProvider, CallRecorder, OpenAiChatProvider,
    OpenAiResponsesProvider, Provider, ProviderStream,
};

pub struct ProviderRouter {
    store: Store,
    clients: crate::network::NetworkClients,
    request_timeout: Duration,
    stream_idle_timeout: Duration,
}

impl ProviderRouter {
    pub fn new(
        store: Store,
        clients: crate::network::NetworkClients,
        request_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Self {
        Self {
            store,
            clients,
            request_timeout,
            stream_idle_timeout,
        }
    }
}

impl Provider for ProviderRouter {
    fn stream(
        &self,
        invocation: ModelInvocation,
        cancellation: CancellationToken,
    ) -> ProviderStream {
        let store = self.store.clone();
        let clients = self.clients.clone();
        let request_timeout = self.request_timeout;
        let stream_idle_timeout = self.stream_idle_timeout;
        Box::pin(try_stream! {
            if cancellation.is_cancelled() {
                return;
            }
            let selected = invocation.request.model.model_id.clone();
            let mut routed = invocation.clone();
            let model = store.configured_model(&selected).await?.ok_or_else(|| Error::Provider(format!("unknown model: {selected}")))?;
            let provider_type = model.provider_type();
            let request_url = model.request_url()?;
            model.configure(&mut routed.request.model);
            if routed.request.model.latency == ModelLatency::Ultrafast && provider_type != ProviderType::OpenAiResponses {
                Err(Error::Config("Ultrafast model selection requires OpenAI Responses".into()))?;
            }
            routed.request.model.extra_params =
                super::request_template::render_json_strings(
                    model.extra_params(),
                    &invocation.conversation_id,
            );
            routed.request.model.model_id = model.model_id.clone();
            let config = ProviderConfig {
                kind: provider_kind(provider_type),
                request_url,
                api_key: model.api_key.clone(),
                custom_headers: routed_request_headers(&model, &invocation.conversation_id)?,
                max_output_tokens: model.max_output_tokens(),
                request_timeout,
            };
            let redactor = request_error_redactor(
                &config.api_key,
                config
                    .custom_headers
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|value| (name.as_str().to_owned(), value.to_owned()))
                    }),
                &config.request_url,
            );
            let recorder = start_recorder(
                &store,
                &routed,
                &model.model_hash,
                &model.display_name,
                provider_type,
                &config.request_url,
                &model.model_id,
            )
            .await?;
            let _cancel_on_drop = recorder.cancel_on_drop();
            let client = match clients.provider_client(request_timeout).await {
                Ok(client) => client,
                Err(error) => {
                    let error = redact_provider_error(error, &redactor);
                    recorder.failed(&error).await?;
                    Err(error)?
                }
            };
            let mut stream =
                build_observed(&config, recorder.clone(), client)?.stream(routed, cancellation.clone());

            let stream_started = std::time::Instant::now();
            tracing::debug!(
                model = %selected,
                request_timeout_ms = request_timeout.as_millis() as u64,
                stream_idle_timeout_ms = stream_idle_timeout.as_millis() as u64,
                "provider stream created"
            );
            let mut last_event_time = std::time::Instant::now();
            let mut event_count: u64 = 0;
            loop {
                let event = match next_provider_event(&mut stream, stream_idle_timeout).await {
                    Ok(Some(event)) => event,
                    Ok(None) => break,
                    Err(_) => {
                        let elapsed_ms = stream_started.elapsed().as_millis() as u64;
                        let error = stream_idle_timeout_error(stream_idle_timeout);
                        tracing::warn!(
                            error = %error,
                            elapsed_ms,
                            event_count,
                            idle_timeout_ms = stream_idle_timeout.as_millis() as u64,
                            "provider stream idle timeout"
                        );
                        Err(error)
                    }
                };
                let now = std::time::Instant::now();
                let gap_ms = now.duration_since(last_event_time).as_millis() as u64;
                let elapsed_ms = now.duration_since(stream_started).as_millis() as u64;
                event_count += 1;
                match event {
                    Ok(event) => {
                        if gap_ms > 5000 {
                            tracing::debug!(
                                gap_ms,
                                elapsed_ms,
                                event = event_name(&event),
                                event_count,
                                "slow gap detected between provider events"
                            );
                        }
                        recorder.event(&event).await?;
                        last_event_time = now;
                        yield event;
                    }
                    Err(error) => {
                        let error = normalize_provider_stream_error(error, request_timeout);
                        let error = redact_provider_error(error, &redactor);
                        tracing::debug!(
                            error = %error,
                            elapsed_ms,
                            gap_ms,
                            event_count,
                            "provider stream error"
                        );
                        recorder.failed(&error).await?;
                        Err(error)?;
                    }
                }
            }
            finish_stream(&recorder, &cancellation, &redactor).await?;
        })
    }
}

/// Captures retry and compaction policy before masking text that can hide its keywords.
pub(super) fn redact_provider_error(error: Error, redactor: &ErrorTextRedactor) -> Error {
    if matches!(&error, Error::ProviderRedacted { .. }) {
        return error;
    }
    let message = match &error {
        Error::Provider(message) => message.clone(),
        Error::Http(error) => error.to_string(),
        _ => return error.redact_with(redactor),
    };
    let retryable = !(is_rejected_request(&message) || is_exhausted_quota(&message));
    let retry_with_compaction = is_context_overflow(&message);
    let truncated = message.len() > 2048;
    let mut safe_message = redactor.redact_truncated(&message, truncated);
    safe_message.truncate(safe_message.floor_char_boundary(2048));
    Error::ProviderRedacted {
        message: safe_message,
        retryable,
        retry_with_compaction,
    }
}

fn event_name(event: &super::ModelEvent) -> &'static str {
    match event {
        super::ModelEvent::Start { .. } => "Start",
        super::ModelEvent::TextStart => "TextStart",
        super::ModelEvent::TextDelta(_) => "TextDelta",
        super::ModelEvent::TextEnd => "TextEnd",
        super::ModelEvent::ThinkingStart => "ThinkingStart",
        super::ModelEvent::ThinkingDelta(_) => "ThinkingDelta",
        super::ModelEvent::ThinkingEnd => "ThinkingEnd",
        super::ModelEvent::ToolCallStart { .. } => "ToolCallStart",
        super::ModelEvent::ToolCallArgumentsDelta { .. } => "ToolCallArgsDelta",
        super::ModelEvent::ToolCallEnd { .. } => "ToolCallEnd",
        super::ModelEvent::ProviderReplayState(_) => "ReplayState",
        super::ModelEvent::Usage(_) => "Usage",
        super::ModelEvent::Done(_) => "Done",
    }
}

async fn start_recorder(
    store: &Store,
    invocation: &ModelInvocation,
    model_hash: &str,
    display_name: &str,
    provider_type: ProviderType,
    request_url: &str,
    model_id: &str,
) -> Result<CallRecorder> {
    CallRecorder::start(
        store.clone(),
        NewLlmCall {
            call_id: invocation.call_id.clone(),
            run_id: invocation.run_id.clone(),
            conversation_id: invocation.conversation_id.clone(),
            provider_call_index: invocation.provider_call_index.min(i64::MAX as u64) as i64,
            model_hash: model_hash.into(),
            provider_type,
            provider_url: request_url.into(),
            request_type: provider_type,
            request_url: request_url.into(),
            model_id: model_id.into(),
            display_name: display_name.into(),
            reasoning_effort: invocation.request.model.reasoning.effort.clone(),
            fast: matches!(
                invocation.request.model.latency,
                ModelLatency::Fast | ModelLatency::Ultrafast
            ),
            message_count: invocation.request.history.len(),
            tool_count: invocation.request.prompt.tools.len(),
        },
    )
    .await
}

async fn finish_stream(
    recorder: &CallRecorder,
    cancellation: &CancellationToken,
    redactor: &ErrorTextRedactor,
) -> Result<()> {
    if recorder.is_finished() {
        return Ok(());
    }
    if cancellation.is_cancelled() {
        recorder.cancelled().await
    } else {
        let error = redact_provider_error(
            Error::Provider("provider stream ended without Done".into()),
            redactor,
        );
        recorder.failed(&error).await?;
        Err(error)
    }
}

fn provider_kind(provider_type: ProviderType) -> ProviderKind {
    match provider_type {
        ProviderType::OpenAiChat => ProviderKind::OpenAiChat,
        ProviderType::OpenAiResponses => ProviderKind::OpenAiResponses,
        ProviderType::Anthropic => ProviderKind::Anthropic,
    }
}

async fn next_provider_event(
    stream: &mut ProviderStream,
    idle_timeout: Duration,
) -> std::result::Result<Option<Result<super::ModelEvent>>, tokio::time::error::Elapsed> {
    tokio::time::timeout(idle_timeout, stream.next()).await
}

fn stream_idle_timeout_error(idle_timeout: Duration) -> Error {
    Error::Provider(format!(
        "provider stream idle timeout: no events received for {} seconds ({} minutes)",
        idle_timeout.as_secs(),
        idle_timeout.as_secs() / 60
    ))
}

fn request_timeout_error(request_timeout: Duration) -> Error {
    Error::Provider(format!(
        "provider request timed out after {} seconds ({} minutes)",
        request_timeout.as_secs(),
        request_timeout.as_secs() / 60
    ))
}

fn normalize_provider_stream_error(error: Error, request_timeout: Duration) -> Error {
    match error {
        Error::Http(source) if source.is_timeout() => request_timeout_error(request_timeout),
        Error::Http(source) if source.is_body() => Error::Provider(format!(
            "provider stream transport failed while reading the response body: {}",
            root_error_message(&source)
        )),
        error => error,
    }
}

fn root_error_message(error: &(dyn std::error::Error + 'static)) -> String {
    let mut current = error;
    while let Some(source) = current.source() {
        current = source;
    }
    current.to_string()
}

pub(super) fn routed_request_headers(
    model: &crate::model::ModelConfig,
    conversation_id: &str,
) -> Result<reqwest::header::HeaderMap> {
    Ok(if model.custom_headers_enabled {
        custom_headers(&model.custom_headers, conversation_id)?
    } else {
        reqwest::header::HeaderMap::new()
    })
}

pub(crate) fn error_redactor_for_model(
    model: &crate::model::ModelConfig,
    conversation_id: &str,
) -> Result<ErrorTextRedactor> {
    let headers = routed_request_headers(model, conversation_id)?;
    Ok(request_error_redactor(
        &model.api_key,
        headers.iter().filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        }),
        &model.request_url()?,
    ))
}

fn custom_headers(
    value: &serde_json::Value,
    conversation_id: &str,
) -> Result<reqwest::header::HeaderMap> {
    let rendered = super::request_template::render_json_strings(value, conversation_id);
    let object = rendered
        .as_object()
        .ok_or_else(|| Error::Config("custom headers must be an object".into()))?;
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in object {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| Error::Config(format!("invalid custom header name: {error}")))?;
        let value = value
            .as_str()
            .ok_or_else(|| Error::Config("custom header values must be strings".into()))?;
        let value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|error| Error::Config(format!("invalid custom header value: {error}")))?;
        headers.insert(name, value);
    }
    Ok(headers)
}

pub fn build(config: &ProviderConfig) -> Result<Arc<dyn Provider>> {
    build_inner(config, None, None)
}

fn build_observed(
    config: &ProviderConfig,
    recorder: CallRecorder,
    client: reqwest::Client,
) -> Result<Arc<dyn Provider>> {
    build_inner(config, Some(recorder), Some(client))
}

fn build_inner(
    config: &ProviderConfig,
    recorder: Option<CallRecorder>,
    client: Option<reqwest::Client>,
) -> Result<Arc<dyn Provider>> {
    let client = match client {
        Some(client) => client,
        None => reqwest::Client::builder()
            .timeout(config.request_timeout)
            .build()?,
    };
    let provider: Arc<dyn Provider> = match config.kind {
        ProviderKind::OpenAiChat => {
            Arc::new(OpenAiChatProvider::new(client, config.clone()).with_recorder(recorder))
        }
        ProviderKind::OpenAiResponses => {
            Arc::new(OpenAiResponsesProvider::new(client, config.clone()).with_recorder(recorder))
        }
        ProviderKind::Anthropic => {
            Arc::new(AnthropicProvider::new(client, config.clone()).with_recorder(recorder))
        }
    };
    Ok(Arc::new(NormalizedProvider::new(provider)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_cursor_conversation_id_in_custom_header_values() {
        let template = serde_json::json!({
            "x-opencode-session-id": "{{SessionId}}",
            "x-label": "cursor/{{SessionId}}"
        });

        let headers = custom_headers(&template, "cursor-conversation-id").unwrap();

        assert_eq!(
            headers.get("x-opencode-session-id").unwrap(),
            "cursor-conversation-id"
        );
        assert_eq!(
            headers.get("x-label").unwrap(),
            "cursor/cursor-conversation-id"
        );
        assert_eq!(template["x-opencode-session-id"], "{{SessionId}}");
    }

    #[tokio::test]
    async fn pending_provider_event_hits_the_idle_timeout() {
        let mut stream: ProviderStream = Box::pin(futures_util::stream::pending());

        let result = next_provider_event(&mut stream, Duration::from_millis(1)).await;

        assert!(result.is_err());
    }

    #[test]
    fn redacted_provider_errors_keep_retry_and_compaction_policy() {
        let short = ErrorTextRedactor::from_values(["ollama".to_owned()]);
        let rejected = redact_provider_error(
            Error::Provider("OpenAI Chat 400 Bad Request: invalid model".into()),
            &short,
        );
        assert!(
            matches!(
                &rejected,
                Error::ProviderRedacted {
                    message,
                    retryable: false,
                    retry_with_compaction: false,
                } if message == "[redacted]"
            ),
            "{rejected:?}"
        );
        let overflow = redact_provider_error(
            Error::Provider("OpenAI Chat 400 Bad Request: context_length_exceeded".into()),
            &short,
        );
        assert!(
            matches!(
                &overflow,
                Error::ProviderRedacted {
                    message,
                    retryable: false,
                    retry_with_compaction: true,
                } if message == "[redacted]"
            ),
            "{overflow:?}"
        );
        let normal = ErrorTextRedactor::from_values(["fixture-api-key".to_owned()]);
        let sanitized = redact_provider_error(
            Error::Provider("OpenAI Chat 401 Unauthorized: fixture-api-key".into()),
            &normal,
        );
        assert!(
            matches!(
                &sanitized,
                Error::ProviderRedacted {
                    message,
                    retryable: false,
                    retry_with_compaction: false,
                } if message == "OpenAI Chat 401 Unauthorized: [redacted]"
            ),
            "{sanitized:?}"
        );
    }

    #[test]
    fn credential_redaction_covers_derived_short_values_and_encoded_url_parts() {
        let short_bearer = ErrorTextRedactor::from_values(["Bearer x".to_owned()]);
        assert_eq!(short_bearer.redact("x marks ordinary text"), "[redacted]");
        let basic = ErrorTextRedactor::from_values(["Basic fixture-basic-credential".to_owned()]);
        assert_eq!(
            basic.redact("echo fixture-basic-credential"),
            "echo [redacted]"
        );
        let json = ErrorTextRedactor::from_values(["fixture\"quoted-secret".to_owned()]);
        assert_eq!(
            json.redact("echo fixture\\\"quoted-secret"),
            "echo [redacted]"
        );
        let encoded = request_error_redactor(
            "fixture-api-key",
            std::iter::empty::<(String, String)>(),
            "https://user%40example.com:pass%3Aword@example.test/v1?sig=fixture%2Fquery%2Bsecret",
        );
        assert_eq!(encoded.redact("user@example.com"), "[redacted]");
        assert_eq!(encoded.redact("pass:word"), "[redacted]");
        assert_eq!(encoded.redact("fixture%2Fquery%2Bsecret"), "[redacted]");
        let url =
            "https://user%40example.com:pass%3Aword@example.test/v1?sig=fixture%2Fquery%2Bsecret";
        assert_eq!(
            encoded.redact(&format!("request to {url} failed")),
            "request to [redacted] failed"
        );
        let ordinary = request_error_redactor(
            "fixture-api-key",
            [("x-label".to_owned(), "app".to_owned())],
            "https://example.test/v1?api-version=2&v=1",
        );
        assert_eq!(
            ordinary.redact("application failed for api-version=2 v=1"),
            "application failed for api-version=2 v=1"
        );
        let long_ordinary = request_error_redactor(
            "fixture-api-key",
            [("x-label".to_owned(), "gateway-proof".to_owned())],
            "https://example.test/v1?note=ordinary-query",
        );
        assert_eq!(
            long_ordinary.redact("gateway-proof ordinary-query url https://example.test/v1"),
            "[redacted] [redacted] url https://example.test/v1"
        );
        let short_credential = request_error_redactor(
            "fixture-api-key",
            [("x-api-key".to_owned(), "abc".to_owned())],
            "https://example.test/v1",
        );
        assert_eq!(short_credential.redact("ordinary text"), "[redacted]");
    }

    #[test]
    fn timeout_errors_state_the_boundary_and_duration() {
        let Error::Provider(idle) = stream_idle_timeout_error(Duration::from_secs(30 * 60)) else {
            panic!("idle timeout must be a provider error");
        };
        assert_eq!(
            idle,
            "provider stream idle timeout: no events received for 1800 seconds (30 minutes)"
        );

        let Error::Provider(request) = request_timeout_error(Duration::from_secs(60 * 60)) else {
            panic!("request timeout must be a provider error");
        };
        assert_eq!(
            request,
            "provider request timed out after 3600 seconds (60 minutes)"
        );
    }

    #[test]
    fn short_complete_error_keeps_suffix_matching_a_secret_prefix() {
        let redactor = ErrorTextRedactor::from_values(["secret-key".to_owned()]);
        let error = redact_provider_error(
            Error::Provider("upstream temporarily fails".into()),
            &redactor,
        );
        assert!(matches!(
            error,
            Error::ProviderRedacted { message, .. } if message == "upstream temporarily fails"
        ));
    }
}
