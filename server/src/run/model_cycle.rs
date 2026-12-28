//! Executes and consumes one streaming provider call.
use std::{collections::btree_map::Entry, collections::BTreeMap, time::Instant};

use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    model::{normalize_tool_name, ProviderReplayState, ToolCall, Usage},
    provider::{FinishReason, ModelEvent, ProviderStream},
};

use super::{RunEvent, RunFailure};

#[derive(Clone, Debug, PartialEq)]
pub struct ModelCycleResult {
    pub model_call_id: String,
    pub text: String,
    pub reasoning: String,
    pub replay_state: Option<ProviderReplayState>,
    pub calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
    pub finish_reason: FinishReason,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelCycleFailure {
    pub failure: RunFailure,
    pub partial_text: String,
    pub partial_reasoning: String,
    pub usage: Option<Usage>,
    pub retryable: bool,
    /// A pre-output context rejection can be retried with a smaller request even
    /// when retrying the identical request (for example HTTP 400) is terminal.
    pub(super) retry_with_compaction: bool,
}

struct OpenTool {
    call: ToolCall,
    ended: bool,
}

/// Only successfully published content commits an attempt. Framing and usage
/// are not generated content; an unfinished tool start already is.
struct CycleOutput<'a> {
    client: &'a mpsc::Sender<RunEvent>,
    published: bool,
    text: String,
    reasoning: String,
    usage: Option<Usage>,
}

impl CycleOutput<'_> {
    async fn send(&mut self, event: RunEvent) -> Result<(), RunFailure> {
        let publishes = matches!(
            event,
            RunEvent::TextDelta(_)
                | RunEvent::ThinkingDelta(_)
                | RunEvent::ThinkingEnd { .. }
                | RunEvent::ToolCallStart { .. }
                | RunEvent::ToolCallArgumentsDelta { .. }
                | RunEvent::ToolCallEnd { .. }
        );
        self.client
            .send(event)
            .await
            .map_err(|_| RunFailure::Client("client event channel closed".into()))?;
        self.published |= publishes;
        Ok(())
    }

    fn interrupted(self, mut cause: RunFailure) -> Box<ModelCycleFailure> {
        if self.published {
            if let RunFailure::Protocol(message)
            | RunFailure::Provider(message)
            | RunFailure::ProviderRedacted { message, .. } = &mut cause
            {
                *message = format!(
                    "model stream interrupted after output; request was not replayed: {message}"
                );
            }
            return terminal_failure(cause, self.text, self.reasoning, self.usage);
        }
        failure(cause, self.text, self.reasoning, self.usage)
    }
}

pub async fn consume_model_cycle(
    mut stream: ProviderStream,
    client: &mpsc::Sender<RunEvent>,
    cancellation: &CancellationToken,
) -> std::result::Result<ModelCycleResult, Box<ModelCycleFailure>> {
    let mut model_call_id = None;
    let mut output = CycleOutput {
        client,
        published: false,
        text: String::new(),
        reasoning: String::new(),
        usage: None,
    };
    let mut text_open = false;
    let mut thinking_started = None::<Instant>;
    let mut tools = BTreeMap::<usize, OpenTool>::new();
    let mut call_ids = std::collections::HashSet::new();
    let mut replay_state: Option<ProviderReplayState> = None;
    let mut finish = None;
    let invalid = |message: &str| Err(RunFailure::Protocol(message.into()));

    loop {
        let next = tokio::select! {
            // Give the provider stream first chance to observe the shared token. Its
            // cancellation branch owns the HTTP response body and recorder cleanup.
            // The second branch remains a fallback for providers that ignore tokens.
            biased;
            next = stream.next() => next,
            _ = cancellation.cancelled() => {
                interrupt_cycle(client, text_open, thinking_started.take()).await;
                return Err(output.interrupted(RunFailure::Client("run was cancelled".into())));
            }
        };
        let Some(next) = next else {
            if cancellation.is_cancelled() {
                interrupt_cycle(client, text_open, thinking_started.take()).await;
                return Err(output.interrupted(RunFailure::Client("run was cancelled".into())));
            }
            break;
        };
        let event = match next {
            Ok(event) => event,
            Err(error) => {
                return Err(output.interrupted(error.into()));
            }
        };
        if finish.is_some() {
            return Err(output.interrupted(RunFailure::Protocol(
                "provider emitted an event after Done".into(),
            )));
        }
        let result = match event {
            ModelEvent::Start { model_call_id: id } => {
                if model_call_id.replace(id).is_some() {
                    invalid("provider emitted duplicate Start")
                } else {
                    Ok(())
                }
            }
            ModelEvent::TextStart => {
                if model_call_id.is_none() {
                    invalid("provider emitted content before Start")
                } else if text_open {
                    invalid("provider emitted duplicate TextStart")
                } else {
                    text_open = true;
                    output.send(RunEvent::TextStart).await
                }
            }
            ModelEvent::TextDelta(delta) => {
                if !text_open {
                    invalid("provider emitted TextDelta before TextStart")
                } else {
                    output.text.push_str(&delta);
                    output.send(RunEvent::TextDelta(delta)).await
                }
            }
            ModelEvent::TextEnd => {
                if !text_open {
                    invalid("provider emitted TextEnd before TextStart")
                } else {
                    text_open = false;
                    output.send(RunEvent::TextEnd).await
                }
            }
            ModelEvent::ThinkingStart => {
                if model_call_id.is_none() {
                    invalid("provider emitted content before Start")
                } else if thinking_started.replace(Instant::now()).is_some() {
                    invalid("provider emitted duplicate ThinkingStart")
                } else {
                    output.send(RunEvent::ThinkingStart).await
                }
            }
            ModelEvent::ThinkingDelta(delta) => {
                if thinking_started.is_none() {
                    invalid("provider emitted ThinkingDelta before ThinkingStart")
                } else {
                    output.reasoning.push_str(&delta);
                    output.send(RunEvent::ThinkingDelta(delta)).await
                }
            }
            ModelEvent::ThinkingEnd => {
                if let Some(started) = thinking_started.take() {
                    output
                        .send(RunEvent::ThinkingEnd {
                            duration: started.elapsed(),
                        })
                        .await
                } else {
                    invalid("provider emitted ThinkingEnd before ThinkingStart")
                }
            }
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                let name = normalize_tool_name(&name);
                let Some(model_call_id) = model_call_id.as_ref() else {
                    return Err(output.interrupted(RunFailure::Protocol(
                        "provider emitted content before Start".into(),
                    )));
                };
                match tools.entry(index) {
                    Entry::Occupied(_) => invalid("provider reused a tool index"),
                    Entry::Vacant(_) if !call_ids.insert(call_id.clone()) => {
                        invalid("provider reused a tool call_id")
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(OpenTool {
                            call: ToolCall {
                                index,
                                call_id: call_id.clone(),
                                model_call_id: model_call_id.clone(),
                                name: name.clone(),
                                arguments_text: String::new(),
                                arguments: serde_json::Value::Null,
                                argument_error: None,
                            },
                            ended: false,
                        });
                        output
                            .send(RunEvent::ToolCallStart {
                                index,
                                call_id,
                                name,
                                model_call_id: model_call_id.clone(),
                            })
                            .await
                    }
                }
            }
            ModelEvent::ToolCallArgumentsDelta { index, delta } => match tools.get_mut(&index) {
                Some(tool) if !tool.ended => {
                    tool.call.arguments_text.push_str(&delta);
                    output
                        .send(RunEvent::ToolCallArgumentsDelta { index, delta })
                        .await
                }
                Some(_) => invalid("provider emitted tool arguments after ToolCallEnd"),
                None => invalid("provider emitted tool arguments for an unknown index"),
            },
            ModelEvent::ToolCallEnd { index } => match tools.get_mut(&index) {
                Some(tool) if !tool.ended => {
                    let arguments = if tool.call.arguments_text.trim().is_empty() {
                        Ok(serde_json::json!({}))
                    } else {
                        serde_json::from_str(&tool.call.arguments_text)
                    };
                    match arguments {
                        Ok(arguments) if arguments.is_object() => {
                            tool.call.arguments = arguments;
                        }
                        Ok(_) => {
                            tool.call.arguments = serde_json::json!({});
                            tool.call.argument_error = Some(format!(
                                "{} arguments must be a JSON object",
                                tool.call.name
                            ));
                        }
                        Err(error) => {
                            tool.call.arguments = serde_json::json!({});
                            tool.call.argument_error = Some(format!(
                                "{} arguments are not valid JSON: {error}",
                                tool.call.name
                            ));
                        }
                    }
                    tool.ended = true;
                    output.send(RunEvent::ToolCallEnd { index }).await
                }
                Some(_) => invalid("provider emitted duplicate ToolCallEnd"),
                None => invalid("provider ended an unknown tool index"),
            },
            ModelEvent::ProviderReplayState(state) => {
                // Reasoning can stream as several segments of the same turn,
                // one replay state per segment. Merge them in order instead of
                // failing the run.
                replay_state = Some(match replay_state.take() {
                    None => state,
                    Some(current) => current.merged_with(state),
                });
                Ok(())
            }
            ModelEvent::Usage(value) => {
                if output.usage.replace(value).is_some() {
                    invalid("provider emitted duplicate Usage")
                } else {
                    output.send(RunEvent::Usage(value)).await
                }
            }
            ModelEvent::Done(reason) => {
                if model_call_id.is_none() {
                    invalid("provider emitted content before Start")
                } else if text_open
                    || thinking_started.is_some()
                    || tools.values().any(|tool| !tool.ended)
                {
                    invalid("provider emitted Done with an open content block")
                } else {
                    finish = Some(reason);
                    Ok(())
                }
            }
        };
        if let Err(cause) = result {
            return Err(output.interrupted(cause));
        }
    }

    let Some(finish_reason) = finish else {
        return Err(output.interrupted(RunFailure::Provider(
            "provider stream reached EOF before Done".into(),
        )));
    };
    let calls = tools
        .into_values()
        .map(|tool| tool.call)
        .collect::<Vec<_>>();
    let has_tool_calls = !calls.is_empty();
    // A length-limited text answer is complete enough to commit; truncated
    // tool arguments must never execute.
    if finish_reason == FinishReason::Length && (has_tool_calls || output.text.trim().is_empty()) {
        return Err(terminal_failure(
            RunFailure::Provider("model stopped before completing the response".into()),
            output.text,
            output.reasoning,
            output.usage,
        ));
    }
    if matches!(finish_reason, FinishReason::ToolUse) != has_tool_calls {
        return Err(output.interrupted(RunFailure::Protocol(
            "finish reason and tool calls disagree".into(),
        )));
    }
    let Some(model_call_id) = model_call_id else {
        return Err(output.interrupted(RunFailure::Protocol(
            "provider completed without Start".into(),
        )));
    };
    Ok(ModelCycleResult {
        model_call_id,
        text: output.text,
        reasoning: output.reasoning,
        replay_state,
        calls,
        usage: output.usage,
        finish_reason,
    })
}

async fn interrupt_cycle(
    client: &mpsc::Sender<RunEvent>,
    text_open: bool,
    thinking_started: Option<Instant>,
) {
    if text_open {
        let _ = client.send(RunEvent::TextEnd).await;
    }
    if let Some(started) = thinking_started {
        let _ = client
            .send(RunEvent::ThinkingEnd {
                duration: started.elapsed(),
            })
            .await;
    }
}

fn failure(
    failure: RunFailure,
    partial_text: String,
    partial_reasoning: String,
    usage: Option<Usage>,
) -> Box<ModelCycleFailure> {
    let retryable = match &failure {
        RunFailure::Protocol(_) => true,
        RunFailure::ProviderRedacted { retryable, .. } => *retryable,
        RunFailure::Provider(message) if is_rejected_request(message) => false,
        RunFailure::Provider(message) if is_exhausted_quota(message) => false,
        RunFailure::Provider(_) => true,
        RunFailure::ProviderRefusal(_) | RunFailure::Store(_) | RunFailure::Client(_) => false,
    };
    let retry_with_compaction = match &failure {
        RunFailure::ProviderRedacted {
            retry_with_compaction,
            ..
        } => *retry_with_compaction,
        RunFailure::Provider(message) => super::compaction::is_context_overflow(message),
        _ => false,
    };
    Box::new(ModelCycleFailure {
        retry_with_compaction,
        failure,
        partial_text,
        partial_reasoning,
        usage,
        retryable,
    })
}

/// A rejected request (wrong key, unknown model, malformed or oversized body)
/// fails identically every time, so retrying it only delays the error the user
/// needs to see. Provider failures are formatted as `<label> <status>: <body>`,
/// so only the head before the body is inspected. 408 and 425 are timing
/// failures and stay retryable.
pub(crate) fn is_rejected_request(message: &str) -> bool {
    let head = message.split_once(": ").map_or(message, |(head, _)| head);
    head.split_whitespace().any(|token| {
        token.len() == 3
            && token.starts_with('4')
            && token.bytes().all(|byte| byte.is_ascii_digit())
            && !matches!(token, "408" | "425" | "429")
    })
}

/// A 429 that means the account is out of quota is not a rate limit: the
/// gateway states when the allowance resets, and retrying inside that window
/// only burns the retry budget. Real logs show whole runs spending eight
/// attempts on "5 小时的使用上限" messages that could never succeed.
pub(crate) fn is_exhausted_quota(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    if !lowered.contains("429") && !lowered.contains("quota") && !lowered.contains("usage limit") {
        return false;
    }
    [
        "insufficient_quota",
        "exceeded your current quota",
        "billing",
        "使用上限",
        "额度已用尽",
        "余额不足",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
}

fn terminal_failure(
    failure: RunFailure,
    partial_text: String,
    partial_reasoning: String,
    usage: Option<Usage>,
) -> Box<ModelCycleFailure> {
    let failure = match failure {
        RunFailure::Provider(message) => RunFailure::ProviderRedacted {
            message,
            retryable: false,
            retry_with_compaction: false,
        },
        RunFailure::ProviderRedacted { message, .. } => RunFailure::ProviderRedacted {
            message,
            retryable: false,
            retry_with_compaction: false,
        },
        other => other,
    };
    Box::new(ModelCycleFailure {
        failure,
        partial_text,
        partial_reasoning,
        usage,
        retryable: false,
        retry_with_compaction: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{ProviderReplayState, Usage},
        provider::{FinishReason, ModelEvent},
    };
    use tokio_stream::wrappers::ReceiverStream;

    #[tokio::test]
    async fn provider_tool_names_are_normalized_when_received() {
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "call".into(),
            }),
            Ok(ModelEvent::ToolCallStart {
                index: 0,
                call_id: "tool-call".into(),
                name: "multi_tool_use.parallel".into(),
            }),
            Ok(ModelEvent::ToolCallEnd { index: 0 }),
            Ok(ModelEvent::Done(FinishReason::ToolUse)),
        ];
        let stream = Box::pin(tokio_stream::iter(events));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);

        let result = consume_model_cycle(stream, &event_tx, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(result.calls[0].name, "multi_tool_use_parallel");
        assert!(matches!(
            event_rx.recv().await,
            Some(RunEvent::ToolCallStart { name, .. }) if name == "multi_tool_use_parallel"
        ));
    }

    /// Providers that stream reasoning as several items emit one
    /// replay state per item. They describe consecutive segments of the same
    /// turn, so the cycle must merge them in order instead of failing the run.
    #[tokio::test]
    async fn consecutive_replay_states_merge_in_order_instead_of_failing() {
        let replay = |id: &str| {
            Ok(ModelEvent::ProviderReplayState(ProviderReplayState {
                provider_kind: "openai_responses".into(),
                value: serde_json::json!({"items":[{"type":"reasoning","id":id}]}),
            }))
        };
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "call".into(),
            }),
            replay("rs-first"),
            replay("rs-second"),
            Ok(ModelEvent::Done(FinishReason::Stop)),
        ];
        let stream = Box::pin(tokio_stream::iter(events));
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(8);

        let result = consume_model_cycle(stream, &event_tx, &CancellationToken::new())
            .await
            .expect("consecutive reasoning replay states must merge");

        let state = result.replay_state.expect("a merged replay state");
        let ids = state.value["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["rs-first", "rs-second"]);
    }

    #[tokio::test]
    async fn usage_is_forwarded_before_the_provider_call_finishes() {
        let (provider_tx, provider_rx) = tokio::sync::mpsc::channel(4);
        let stream = Box::pin(ReceiverStream::new(provider_rx));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);
        let cancellation = CancellationToken::new();
        let cycle_cancellation = cancellation.clone();
        let cycle = tokio::spawn(async move {
            consume_model_cycle(stream, &event_tx, &cycle_cancellation).await
        });
        let usage = Usage {
            input_tokens: Some(100),
            context_input_tokens: Some(100),
            output_tokens: Some(20),
            total_tokens: Some(120),
            ..Default::default()
        };

        provider_tx
            .send(Ok(ModelEvent::Start {
                model_call_id: "call".into(),
            }))
            .await
            .unwrap();
        provider_tx
            .send(Ok(ModelEvent::Usage(usage)))
            .await
            .unwrap();

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, RunEvent::Usage(value) if value == usage));
        assert!(!cycle.is_finished(), "usage must arrive before Done");

        provider_tx
            .send(Ok(ModelEvent::Done(FinishReason::Stop)))
            .await
            .unwrap();
        drop(provider_tx);
        let result = cycle.await.unwrap().unwrap();
        assert_eq!(result.usage, Some(usage));
        assert!(event_rx.try_recv().is_err(), "usage must be forwarded once");
    }

    #[tokio::test]
    async fn a_closed_downstream_is_a_terminal_client_failure() {
        let (client, events) = mpsc::channel(1);
        drop(events);
        let stream = Box::pin(tokio_stream::iter([
            Ok(ModelEvent::Start {
                model_call_id: "id".into(),
            }),
            Ok(ModelEvent::TextStart),
        ]));
        let error = consume_model_cycle(stream, &client, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(error.failure, RunFailure::Client(_)));
        assert!(!error.retryable);
    }

    #[tokio::test]
    async fn framing_and_accounting_without_content_leave_a_disconnect_retryable() {
        let (client, _events) = mpsc::channel(4);
        let usage = Usage {
            input_tokens: Some(5),
            ..Default::default()
        };
        let stream = Box::pin(tokio_stream::iter([
            Ok(ModelEvent::Start {
                model_call_id: "id".into(),
            }),
            Ok(ModelEvent::Usage(usage)),
            Ok(ModelEvent::TextStart),
            Err(crate::Error::Provider("connection reset".into())),
        ]));
        let error = consume_model_cycle(stream, &client, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.retryable);
        assert_eq!(error.usage, Some(usage));
    }

    #[test]
    fn other_provider_errors_are_retryable() {
        let result = failure(
            RunFailure::Provider("Anthropic 502 Bad Gateway".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(result.retryable);
        let timeout = failure(
            RunFailure::Provider("Anthropic 408 Request Timeout".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(timeout.retryable);
    }

    #[test]
    fn rejected_requests_are_not_retryable() {
        // Verbatim from a wedged conversation: eight retries of the same
        // over-limit prompt only delayed the error by forty seconds.
        let too_long = failure(
            RunFailure::Provider(
                "Anthropic 400 Bad Request: {\"type\":\"error\",\"error\":{\"type\":\
                 \"invalid_request_error\",\"message\":\"prompt is too long: 1002148 \
                 tokens > 1000000 maximum\"}}"
                    .into(),
            ),
            String::new(),
            String::new(),
            None,
        );
        assert!(!too_long.retryable);
        let unauthorized = failure(
            RunFailure::Provider("OpenAI Chat 401 Unauthorized: invalid api key".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(!unauthorized.retryable);
        // A status-looking number inside the body is not a status code.
        let body_number = failure(
            RunFailure::Provider("Anthropic 502 Bad Gateway: upstream returned 400".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(body_number.retryable);
    }

    #[test]
    fn an_exhausted_quota_is_not_retried() {
        // Verbatim from the local database: the gateway states when the
        // allowance resets, so no retry inside the window can succeed.
        for message in [
            "OpenAI Chat 429 Too Many Requests: {\"error\":{\"code\":\"1308\",\"message\":\
             \"已达到 5 小时的使用上限。您的限额将在 2026-10-14 19:20:52 重置\"}}",
            "OpenAI Chat 429 Too Many Requests: {\"error\":{\"code\":\"insufficient_quota\",\
             \"message\":\"You exceeded your current quota, please check your plan and billing details\"}}",
        ] {
            let exhausted = failure(
                RunFailure::Provider(message.into()),
                String::new(),
                String::new(),
                None,
            );
            assert!(!exhausted.retryable, "{message}");
        }
        // A plain rate limit is still worth retrying.
        let rate_limited = failure(
            RunFailure::Provider(
                "OpenAI Chat 429 Too Many Requests: {\"error\":{\"code\":\"1302\",\
                 \"message\":\"您的账户已达到速率限制，请您控制请求频率\"}}"
                    .into(),
            ),
            String::new(),
            String::new(),
            None,
        );
        assert!(rate_limited.retryable);
    }

    #[test]
    fn redacted_provider_policy_uses_classification_captured_before_masking() {
        let rejected = failure(
            RunFailure::ProviderRedacted {
                message: "[redacted]".into(),
                retryable: false,
                retry_with_compaction: true,
            },
            String::new(),
            String::new(),
            None,
        );
        assert!(!rejected.retryable);
        assert!(rejected.retry_with_compaction);
        let retryable = failure(
            RunFailure::ProviderRedacted {
                message: "[redacted]".into(),
                retryable: true,
                retry_with_compaction: false,
            },
            String::new(),
            String::new(),
            None,
        );
        assert!(retryable.retryable);
        assert!(!retryable.retry_with_compaction);
    }

    #[test]
    fn terminal_raw_provider_failure_is_unretryable_on_the_wire() {
        let failed = terminal_failure(
            RunFailure::Provider("model stopped before completing the response".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(!failed.retryable);
        assert!(!failed.retry_with_compaction);
        assert!(matches!(
            &failed.failure,
            RunFailure::ProviderRedacted {
                retryable: false,
                retry_with_compaction: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_length_limited_answer_keeps_the_text_it_produced() {
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "call".into(),
            }),
            Ok(ModelEvent::TextStart),
            Ok(ModelEvent::TextDelta("half an ans".into())),
            Ok(ModelEvent::TextEnd),
            Ok(ModelEvent::Done(FinishReason::Length)),
        ];
        let stream = Box::pin(tokio_stream::iter(events));
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(8);

        let result = consume_model_cycle(stream, &event_tx, &CancellationToken::new())
            .await
            .expect("a truncated answer is a completed turn");
        assert_eq!(result.text, "half an ans");
        assert_eq!(result.finish_reason, FinishReason::Length);
    }

    #[tokio::test]
    async fn a_length_limited_answer_with_tool_calls_still_fails() {
        // A cut-off tool call has no complete arguments, so it cannot be
        // executed; that case stays a failure.
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "call".into(),
            }),
            Ok(ModelEvent::ToolCallStart {
                index: 0,
                call_id: "tool".into(),
                name: "Read".into(),
            }),
            Ok(ModelEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: "{\"path\":\"/a\"}".into(),
            }),
            Ok(ModelEvent::ToolCallEnd { index: 0 }),
            Ok(ModelEvent::Done(FinishReason::Length)),
        ];
        let stream = Box::pin(tokio_stream::iter(events));
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(8);

        let error = consume_model_cycle(stream, &event_tx, &CancellationToken::new())
            .await
            .expect_err("a truncated tool round cannot run");
        assert!(matches!(
            error.failure,
            RunFailure::ProviderRedacted {
                retryable: false,
                retry_with_compaction: false,
                ..
            }
        ));
    }
}
