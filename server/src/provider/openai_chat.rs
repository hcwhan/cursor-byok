//! Implements the OpenAI Chat Completions provider adapter.
use std::collections::BTreeMap;

use async_stream::try_stream;
use base64::{engine::general_purpose::STANDARD, Engine};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};

use crate::{
    config::ProviderConfig,
    model::{
        ContentPart, ModelInvocation, ModelLatency, ProjectedContent, ProjectedMessage, Role,
        ToolCallContent, Usage,
    },
    Error, Result,
};

use super::{
    apply_body_allowlist, apply_openai_prompt_cache_key,
    attempt::{send_once, Attempt},
    map_sse_error, merge_extra_params, provider_event_error,
    recorder::recorded_headers,
    CallRecorder, FinishReason, ModelEvent, Provider, ProviderStream,
};

#[derive(Default)]
struct ChatToolState {
    call_id: String,
    name: String,
    arguments: ChatArguments,
    sent_string_delta: bool,
    started: bool,
}

#[derive(Default)]
struct ChatArguments {
    text: String,
    object: Option<Map<String, Value>>,
    // Only discard a covered prefix if later strings do not in fact complete it.
    covered_prefix: usize,
}

impl ChatArguments {
    fn push(&mut self, part: Option<&Value>) -> Result<()> {
        match part {
            Some(Value::String(fragment)) => self.text.push_str(fragment),
            Some(Value::Object(patch)) => {
                let object = self.object.get_or_insert_with(Map::new);
                Self::merge_text(&mut self.text, object, &mut self.covered_prefix, false)?;
                // A full snapshot may replace its own unfinished string prefix.
                if !self.text.is_empty()
                    && serde_json::to_string(patch)?.starts_with(self.text.trim_start())
                {
                    self.covered_prefix = self.text.len();
                }
                merge_fields(object, patch.clone());
            }
            None | Some(Value::Null) => {}
            _ => {
                return Err(Error::Provider(
                    "OpenAI Chat tool arguments must be string fragments or objects".into(),
                ))
            }
        }
        Ok(())
    }

    fn merge_text(
        text: &mut String,
        object: &mut Map<String, Value>,
        covered: &mut usize,
        finished: bool,
    ) -> Result<()> {
        while !text.is_empty() {
            let mut patches =
                serde_json::Deserializer::from_str(text).into_iter::<Map<String, Value>>();
            let result =
                patches.try_for_each(|patch| patch.map(|fields| merge_fields(object, fields)));
            let consumed = patches.byte_offset();
            text.drain(..consumed);
            *covered = covered.saturating_sub(consumed);
            match result {
                Ok(()) => break,
                Err(e) if !finished && e.is_eof() => break,
                Err(_) if *covered > 0 => { text.drain(..std::mem::take(covered)); }
                Err(e) => return Err(Error::Provider(format!(
                    "OpenAI Chat string tool arguments mixed with object patches must encode JSON objects: {e}"
                ))),
            }
        }
        Ok(())
    }

    fn finish(mut self, interrupted: bool) -> Result<String> {
        let Some(mut object) = self.object else {
            // Preserve the original spelling (including malformed arguments) for tool validation.
            return Ok(self.text);
        };
        // A truncation can end mid-field; preserve complete fields and the upstream stop reason.
        Self::merge_text(
            &mut self.text,
            &mut object,
            &mut self.covered_prefix,
            !interrupted,
        )?;
        Ok(serde_json::to_string(&object)?)
    }
}

fn merge_fields(target: &mut Map<String, Value>, patch: Map<String, Value>) {
    for (key, value) in patch {
        match (target.get_mut(&key), value) {
            (Some(Value::Object(current)), Value::Object(fields)) => merge_fields(current, fields),
            (_, replacement) => {
                target.insert(key, replacement);
            }
        }
    }
}

pub struct OpenAiChatProvider {
    client: reqwest::Client,
    config: ProviderConfig,
    recorder: Option<CallRecorder>,
}

impl OpenAiChatProvider {
    pub fn new(client: reqwest::Client, config: ProviderConfig) -> Self {
        Self {
            client,
            config,
            recorder: None,
        }
    }

    pub fn with_recorder(mut self, recorder: Option<CallRecorder>) -> Self {
        self.recorder = recorder;
        self
    }
}

impl Provider for OpenAiChatProvider {
    fn stream(
        &self,
        invocation: ModelInvocation,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> ProviderStream {
        let client = self.client.clone();
        let config = self.config.clone();
        let recorder = self.recorder.clone();
        super::compat::filter_text(try_stream! {
            let ModelInvocation { call_id, conversation_id, request, .. } = invocation;
            tracing::debug!(
                model = %request.model.model_id,
                call_id = %call_id,
                history_len = request.history.len(),
                tools_count = request.prompt.tools.len(),
                "OpenAI Chat provider stream started"
            );
            let messages = openai_chat_messages(&request.prompt.instructions, &request.history)?;
            let mut body = json!({
                "model": request.model.model_id,
                "messages": messages,
                "stream": true,
                "stream_options": {"include_usage": true}
            });
            if !request.prompt.tools.is_empty() {
                body["tools"] = json!(request.prompt.tools.iter().map(|tool| json!({"type":"function","function":{
                    "name": tool.name, "description": tool.description, "parameters": tool.parameters
                }})).collect::<Vec<_>>());
            }
            apply_model(&mut body, &request.model, &config)?;
            apply_openai_prompt_cache_key(&mut body, &request.model.model_id, &conversation_id)?;
            apply_body_allowlist(&mut body, config.allowed_body_fields.as_ref())?;
            let request_headers = recorded_headers(&config, &[("content-type", "application/json")]);
            if let Some(recorder) = &recorder {
                recorder.request(request_headers.clone(), &body).await?;
            }
            let attempt = send_once(
                "OpenAI Chat",
                || client.post(&config.request_url)
                    .bearer_auth(&config.api_key).headers(config.custom_headers.clone()).json(&body),
                &cancellation,
                recorder.as_ref(),
            ).await?;
            let Attempt::Response(response) = attempt else { return };
            yield ModelEvent::Start { model_call_id: call_id };
            let chunk_recorder = recorder.clone();
            let chunks = response.bytes_stream()
                .map(|chunk| chunk.map_err(Error::from))
                .then(move |chunk| {
                    let recorder = chunk_recorder.clone();
                    async move {
                        let chunk = chunk?;
                        if let Some(recorder) = recorder { recorder.response_chunk(&chunk).await?; }
                        Ok::<_, Error>(chunk)
                    }
                });
            let source = chunks.eventsource();
            futures_util::pin_mut!(source);
            let mut text_open = false;
            let mut thinking_open = false;
            let mut reasoning = String::new();
            let mut tools = BTreeMap::<usize, ChatToolState>::new();
            // The native API specifies append-only strings. Gateways may send a later
            // object patch which replaces any key; previously emitted JSON cannot be rewound.
            let native_strings = config.request_url.starts_with("https://api.openai.com/");
            let mut final_usage = None;
            let mut finish = None;
            let mut saw_done_marker = false;
            let mut loop_iteration: u64 = 0;
            loop {
                loop_iteration += 1;
                let event = tokio::select! {
                    _ = cancellation.cancelled() => {
                        tracing::debug!(
                            iteration = loop_iteration,
                            saw_done_marker,
                            tool_count = tools.len(),
                            "OpenAI Chat stream cancelled"
                        );
                        return;
                    }
                    event = source.next() => event,
                };
                let Some(event) = event else {
                    tracing::debug!(
                        iteration = loop_iteration,
                        saw_done_marker,
                        "OpenAI Chat SSE stream ended"
                    );
                    break;
                };
                let event = event.map_err(|error| {
                    tracing::debug!(iteration = loop_iteration, error = %error, "OpenAI Chat SSE event failed");
                    map_sse_error("OpenAI Chat", error)
                })?;
                if event.data == "[DONE]" { saw_done_marker = true; break; }
                let value: Value = serde_json::from_str(&event.data)?;
                if let Some(error) = provider_event_error("OpenAI Chat", &value) {
                    Err(error)?;
                }
                if let Some(usage) = value.get("usage").filter(|value| !value.is_null()) {
                    final_usage = Some(openai_usage(usage));
                }
                let Some(choice) = value.get("choices").and_then(Value::as_array).and_then(|values| values.first()) else { continue; };
                let delta = choice.get("delta").unwrap_or(&Value::Null);
                if let Some(reasoning_delta) = delta.get("reasoning_content").or_else(|| delta.get("reasoning")).and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    if !thinking_open { thinking_open = true; yield ModelEvent::ThinkingStart; }
                    reasoning.push_str(reasoning_delta);
                    yield ModelEvent::ThinkingDelta(reasoning_delta.into());
                }
                if let Some(content) = delta.get("content").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    if thinking_open { thinking_open = false; yield ModelEvent::ThinkingEnd; }
                    if !text_open { text_open = true; yield ModelEvent::TextStart; }
                    yield ModelEvent::TextDelta(content.into());
                }
                if let Some(tool_deltas) = delta.get("tool_calls").and_then(Value::as_array) {
                    for (position, tool) in tool_deltas.iter().enumerate() {
                        let index = tool.get("index").and_then(Value::as_u64).map_or(position, |index| index as usize);
                        let id = tool.get("id").and_then(Value::as_str);
                        let function = tool.get("function").unwrap_or(&Value::Null);
                        let name = function.get("name").and_then(Value::as_str);
                        for event in update_chat_tool(index, id, name, function.get("arguments"), native_strings, &mut tools)? { yield event; }
                    }
                }
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    if !finish.is_some_and(ChatFinish::interrupted) {
                        finish = finish.max(Some(ChatFinish::from_label(reason)));
                    }
                }
            }
            if thinking_open { yield ModelEvent::ThinkingEnd; }
            if text_open { yield ModelEvent::TextEnd; }
            for (index, tool) in &mut tools {
                if !tool.started {
                    if tool.name.is_empty() {
                        Err(Error::Provider("OpenAI Chat tool call is missing name".into()))?;
                    }
                    if tool.call_id.is_empty() {
                        tool.call_id = format!("call-{index}");
                    }
                    tool.started = true;
                    yield ModelEvent::ToolCallStart { index: *index, call_id: tool.call_id.clone(), name: tool.name.clone() };
                }
                let delta = std::mem::take(&mut tool.arguments).finish(finish.is_some_and(ChatFinish::interrupted))?;
                if !delta.is_empty() {
                    yield ModelEvent::ToolCallArgumentsDelta { index: *index, delta };
                }
                yield ModelEvent::ToolCallEnd { index: *index };
            }
            if let Some(usage) = final_usage { yield ModelEvent::Usage(usage); }
            if !reasoning.is_empty() {
                yield ModelEvent::ProviderReplayState(crate::model::ProviderReplayState {
                    provider_kind: "openai_chat".into(),
                    value: json!({"reasoning_content": reasoning}),
                });
            }
            let finish = finish.or(saw_done_marker.then_some(ChatFinish::Stop))
                .ok_or_else(|| Error::Provider("OpenAI Chat stream ended without finish_reason".into()))?;
            yield ModelEvent::Done(finish.resolve(!tools.is_empty()));
        })
    }
}

fn apply_model(
    body: &mut Value,
    model: &crate::model::ModelSpec,
    config: &ProviderConfig,
) -> Result<()> {
    let object = body
        .as_object_mut()
        .ok_or_else(|| Error::Provider("OpenAI Chat request body is not an object".into()))?;
    if let Some(effort) = &model.reasoning.effort {
        object.insert("reasoning_effort".into(), json!(effort));
    }
    if model.latency == ModelLatency::Fast {
        object.insert("service_tier".into(), json!("fast"));
    }
    merge_extra_params(body, &model.extra_params)?;
    match (body.get("max_tokens"), body.get("max_completion_tokens")) {
        (Some(_), Some(_)) => {
            return Err(Error::Config(
                "OpenAI Chat max_tokens and max_completion_tokens are mutually exclusive".into(),
            ))
        }
        (None, None) => {
            if let Some(max) = model.max_output_tokens.or(config.max_output_tokens) {
                body[output_limit_field(&model.model_id, config)] = json!(max);
            }
        }
        _ => {}
    }
    Ok(())
}

fn output_limit_field(id: &str, config: &ProviderConfig) -> &'static str {
    if let Some(fields) = &config.allowed_body_fields {
        match (
            fields.contains("max_tokens"),
            fields.contains("max_completion_tokens"),
        ) {
            (true, false) => return "max_tokens",
            (false, true) => return "max_completion_tokens",
            _ => {}
        }
    }
    let id = id.to_ascii_lowercase();
    let name = id.strip_prefix("openai/").unwrap_or(&id);
    let family = name.split(['-', '.', ':']).next();
    let gpt_major = name
        .strip_prefix("gpt-")
        .and_then(|v| v.split(['-', '.', ':']).next()?.parse::<u32>().ok());
    if matches!(family, Some("o1" | "o3" | "o4")) || gpt_major.is_some_and(|v| v >= 5) {
        "max_completion_tokens"
    } else {
        "max_tokens"
    }
}

fn openai_chat_messages(instructions: &str, messages: &[ProjectedMessage]) -> Result<Vec<Value>> {
    let mut output = Vec::with_capacity(messages.len() + usize::from(!instructions.is_empty()));
    if !instructions.is_empty() {
        output.push(json!({"role": "system", "content": instructions}));
    }
    let mut tool_images = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let mut value = Map::new();
        value.insert(
            "role".into(),
            Value::String(role_name(&message.role).into()),
        );
        match &message.content {
            ProjectedContent::Parts(parts) => {
                value.insert("content".into(), chat_content(&message.role, parts)?);
            }
            ProjectedContent::Assistant {
                text,
                replay_state,
                calls,
                ..
            } => {
                let replay_reasoning = replay_state
                    .as_ref()
                    .filter(|state| state.provider_kind == "openai_chat")
                    .and_then(|state| state.value.get("reasoning_content"))
                    .and_then(Value::as_str)
                    .filter(|reasoning| !reasoning.is_empty());

                // Chat Completions rejects an empty assistant content string. Tool-call
                // assistant messages use null content, while an assistant with no visible
                // content at all does not need to be sent.
                if text.is_empty() && calls.is_empty() && replay_reasoning.is_none() {
                    continue;
                }
                value.insert(
                    "content".into(),
                    if text.is_empty() {
                        Value::Null
                    } else {
                        Value::String(text.clone())
                    },
                );
                if let Some(reasoning) = replay_reasoning {
                    value.insert("reasoning_content".into(), Value::String(reasoning.into()));
                }
                if !calls.is_empty() {
                    value.insert(
                        "tool_calls".into(),
                        Value::Array(
                            calls
                                .iter()
                                .map(openai_tool_call)
                                .collect::<Result<Vec<_>>>()?,
                        ),
                    );
                }
            }
            ProjectedContent::ToolResult(result) => {
                value.insert("content".into(), Value::String(result.content.clone()));
                if result
                    .provider_parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::Image { .. }))
                {
                    tool_images.push(ContentPart::Text {
                        text: format!("Images from tool call {}:", result.call_id),
                    });
                    tool_images.extend(
                        result
                            .provider_parts
                            .iter()
                            .filter(|p| matches!(p, ContentPart::Image { .. }))
                            .cloned(),
                    );
                }
                value.insert("tool_call_id".into(), Value::String(result.call_id.clone()));
            }
        }
        output.push(Value::Object(value));
        // Chat accepts image_url only in user messages. All parallel tool replies
        // must precede that user message to keep the assistant's calls paired.
        if !tool_images.is_empty()
            && messages
                .get(index + 1)
                .is_none_or(|next| next.role != Role::Tool)
        {
            output.push(json!({"role":"user", "content":chat_content(&Role::User,&tool_images)?}));
            tool_images.clear();
        }
    }
    Ok(output)
}

fn chat_content(_role: &Role, parts: &[ContentPart]) -> Result<Value> {
    let mut text = String::new();
    let mut only_text = true;
    for part in parts {
        match part {
            ContentPart::Text { text: part } => text.push_str(part),
            ContentPart::Image { .. } => {
                only_text = false;
                break;
            }
        }
    }
    if only_text {
        return Ok(Value::String(text));
    }
    Ok(Value::Array(
        parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => Ok(json!({"type":"text", "text":text})),
                ContentPart::Image { mime_type, data } => Ok(json!({
                    "type":"image_url",
                    "image_url":{"url":format!(
                        "data:{mime_type};base64,{}",
                        STANDARD.encode(data)
                    )},
                })),
            })
            .collect::<Result<Vec<_>>>()?,
    ))
}

fn openai_tool_call(call: &ToolCallContent) -> Result<Value> {
    Ok(json!({
        "id": call.call_id,
        "type": "function",
        "function": {
            "name": call.name,
            "arguments": serde_json::to_string(&call.arguments)?,
        }
    }))
}

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// Ordered so that a late ordinary stop cannot authorize a truncated or filtered tool.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ChatFinish {
    Stop,
    Tool,
    Length,
    Filtered,
}

impl ChatFinish {
    fn from_label(value: &str) -> Self {
        match value {
            "tool_calls" | "function_call" => Self::Tool,
            "length" => Self::Length,
            "content_filter" => Self::Filtered,
            _ => Self::Stop,
        }
    }

    fn interrupted(self) -> bool {
        matches!(self, Self::Length | Self::Filtered)
    }

    fn resolve(self, has_tools: bool) -> FinishReason {
        match self {
            Self::Stop if has_tools => FinishReason::ToolUse,
            Self::Tool => FinishReason::ToolUse,
            Self::Length => FinishReason::Length,
            Self::Stop | Self::Filtered => FinishReason::Stop,
        }
    }
}

fn update_chat_tool(
    index: usize,
    call_id: Option<&str>,
    name: Option<&str>,
    arguments: Option<&Value>,
    native_strings: bool,
    tools: &mut BTreeMap<usize, ChatToolState>,
) -> Result<Vec<ModelEvent>> {
    let tool = tools.entry(index).or_default();
    if let Some(call_id) = call_id {
        merge_chat_fragment(&mut tool.call_id, call_id);
    }
    if let Some(name) = name {
        merge_chat_fragment(&mut tool.name, name);
    }
    if tool.sent_string_delta && arguments.is_some_and(Value::is_object) {
        return Err(Error::Provider("native OpenAI Chat tool arguments switched to object patches after emitting string deltas".into()));
    }
    tool.arguments.push(arguments)?;

    let mut events = Vec::new();
    if !tool.started && !tool.call_id.is_empty() && !tool.name.is_empty() {
        tool.started = true;
        events.push(ModelEvent::ToolCallStart {
            index,
            call_id: tool.call_id.clone(),
            name: tool.name.clone(),
        });
    }
    if tool.started {
        if native_strings && tool.arguments.object.is_none() {
            let delta = std::mem::take(&mut tool.arguments.text);
            if !delta.is_empty() {
                tool.sent_string_delta = true;
                events.push(ModelEvent::ToolCallArgumentsDelta { index, delta });
            }
        } else if events.is_empty()
            && arguments.is_some_and(|a| a.is_object() || a.as_str().is_some_and(|s| !s.is_empty()))
        {
            // Progress must still reach the idle watchdog while mutable patches accumulate.
            events.push(ModelEvent::ToolCallArgumentsDelta {
                index,
                delta: String::new(),
            });
        }
    }
    Ok(events)
}

fn merge_chat_fragment(target: &mut String, fragment: &str) {
    if target == fragment || target.ends_with(fragment) {
        return;
    }
    if fragment.starts_with(target.as_str()) {
        *target = fragment.into();
    } else {
        target.push_str(fragment);
    }
}

pub(crate) fn openai_usage(value: &Value) -> Usage {
    let input_tokens = value.get("prompt_tokens").and_then(Value::as_u64);
    Usage {
        input_tokens,
        context_input_tokens: input_tokens,
        output_tokens: value.get("completion_tokens").and_then(Value::as_u64),
        total_tokens: value.get("total_tokens").and_then(Value::as_u64),
        cache_read_tokens: value
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64),
        cache_write_tokens: None,
        reasoning_tokens: value
            .pointer("/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_tool_images_follow_all_tool_replies_in_a_user_message() {
        let result = |id: &str, parts: Vec<ContentPart>| ProjectedMessage {
            message_id: id.into(),
            role: Role::Tool,
            content: ProjectedContent::ToolResult(crate::model::ToolResultContent {
                call_id: id.into(),
                name: "screen".into(),
                content: format!("output {id}"),
                is_error: false,
                image: None,
                provider_parts: parts,
            }),
        };
        let messages = openai_chat_messages(
            "",
            &[
                result(
                    "first",
                    vec![ContentPart::Image {
                        mime_type: "image/png".into(),
                        data: vec![1, 2, 3],
                    }],
                ),
                result("second", vec![]),
            ],
        )
        .unwrap();
        assert_eq!(messages[0]["content"], "output first");
        assert_eq!(messages[1]["tool_call_id"], "second");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(
            messages[2]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AQID"
        );
    }

    #[test]
    fn observed_tool_calls_outrank_ordinary_stop_reasons() {
        assert_eq!(
            ChatFinish::from_label("stop").resolve(true),
            FinishReason::ToolUse
        );
        assert_eq!(
            ChatFinish::from_label("").resolve(true),
            FinishReason::ToolUse
        );
    }

    #[test]
    fn content_filter_never_executes_observed_tool_calls() {
        assert_eq!(
            ChatFinish::from_label("content_filter").resolve(true),
            FinishReason::Stop
        );
        assert_eq!(
            ChatFinish::from_label("content_filter").resolve(false),
            FinishReason::Stop
        );
    }

    #[test]
    fn finish_reason_mapping_without_tool_calls_is_unchanged() {
        assert_eq!(
            ChatFinish::from_label("stop").resolve(false),
            FinishReason::Stop
        );
        assert_eq!(
            ChatFinish::from_label("content_filter").resolve(false),
            FinishReason::Stop
        );
        assert_eq!(
            ChatFinish::from_label("").resolve(false),
            FinishReason::Stop
        );
        assert_eq!(
            ChatFinish::from_label("tool_calls").resolve(false),
            FinishReason::ToolUse
        );
        assert_eq!(
            ChatFinish::from_label("function_call").resolve(false),
            FinishReason::ToolUse
        );
    }

    #[test]
    fn a_truncated_response_stays_truncated_even_with_tool_calls() {
        assert_eq!(
            ChatFinish::from_label("length").resolve(true),
            FinishReason::Length
        );
        assert_eq!(
            ChatFinish::from_label("length").resolve(false),
            FinishReason::Length
        );
    }
}
