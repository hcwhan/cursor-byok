//! Runs a Cursor turn on the conversation's managed `agy acp` agent session:
//! the agent's own prompt, tools and model, translated into Cursor events.
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    cursor::{
        checkpoint::{CheckpointBuilder, StepBuffer},
        compile::CursorRunContext,
        protocol::{events, proto::agent::v1 as pb},
        tools::{codec, runtime::WorkspaceLocation, tool_call_result::ToolCompletion},
        transport::TransportHandle,
    },
    model::{
        CanonicalMessage, ContentPart, MessageContent, NewLlmCall, Origin, PreparedRun,
        ProviderType, Role, RunAction, ToolCall, ToolResult, Usage,
    },
    provider::{
        acp::{self, AgentEvent, AgentSessionRequest, AgentToolCall},
        CallRecorder, FinishReason, ModelEvent,
    },
    run::RunPort,
    store::{RunStatus, Store},
    Error, Result,
};

use super::{RunFinish, TransportFinish};

/// Everything [`native_plan`] confirmed for one native run.
pub(crate) struct NativeRun {
    manager: Arc<acp::AcpAgentManager>,
    cwd: PathBuf,
    additional_dirs: Vec<PathBuf>,
    /// The BYOK model hash (`acp-…`) for the call record.
    model_hash: String,
    /// The agent's own model id (`gemini-3-pro`).
    model_id: String,
    display_name: String,
    effort: Option<String>,
    /// agy's `session/set_mode` target.
    mode: &'static str,
    binary_request: Option<String>,
    /// The conversation's bridged MCP endpoint, when the turn has tools.
    pub(crate) bridge: Option<BridgeEndpoint>,
}

/// What the agent's `mcpServers` need from the bridge: the config entry the
/// session opens with, and the bridge to drop (unregistering it) at turn end.
pub(crate) struct BridgeEndpoint {
    config: Value,
    #[allow(dead_code)]
    bridge: std::sync::Arc<super::grok_build::Bridge>,
}

impl BridgeEndpoint {
    pub(crate) fn new(config: Value, bridge: std::sync::Arc<super::grok_build::Bridge>) -> Self {
        Self { config, bridge }
    }
}

/// The native path applies when the turn is a plain user turn on a local
/// workspace and the channel's `native_agent` flag is on. Anything else —
/// subagents, compaction, background completion, remote workspaces — stays on
/// the stateless engine, which reaches the same models through the proxy.
pub(crate) async fn native_plan(
    request: &pb::AgentRunRequest,
    prepared: &PreparedRun,
    context: &CursorRunContext,
    store: &Store,
    agent_manager: Option<&Arc<acp::AcpAgentManager>>,
    is_subagent: bool,
    bridge: Option<BridgeEndpoint>,
) -> Option<NativeRun> {
    let manager = agent_manager?.clone();
    if context.exec.minimal_mode
        || context.exec.workspace_location != WorkspaceLocation::Local
        || !prepared.model.model_id.starts_with(acp::PREFIX)
        || request.subagent_type_name.is_some()
        || is_subagent
        || prepared.action != RunAction::Start
        || context.compacting
        || context.background_completion
    {
        return None;
    }
    let catalog = store.acp_catalog().await.ok().flatten()?;
    if !catalog.native_agent {
        return None;
    }
    let model = catalog
        .configurations()
        .find(|model| model.model_hash == prepared.model.model_id)?;
    let mut workspace_dirs = context
        .exec
        .workspace_paths
        .iter()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_dir());
    let cwd = workspace_dirs.next()?;
    Some(NativeRun {
        manager,
        cwd,
        additional_dirs: workspace_dirs.collect(),
        model_hash: prepared.model.model_id.clone(),
        model_id: model.model_id.clone(),
        display_name: model.display_name.clone(),
        effort: prepared.model.reasoning.effort.clone(),
        mode: match context.mode {
            m if m == pb::AgentMode::Ask as i32 || m == pb::AgentMode::Plan as i32 => "plan",
            _ => "auto",
        },
        binary_request: catalog.binary_path.clone(),
        bridge,
    })
}

/// Runs the whole turn: commits the user message, prompts the bound agy
/// session, relays its cards to Cursor, then publishes the settled checkpoint.
/// The transport finishes when the turn does — a queued follow-up reopens the
/// stream on the same conversation (and the same agy session).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    mut plan: NativeRun,
    handle: TransportHandle,
    prepared: PreparedRun,
    context: CursorRunContext,
    store: Store,
    mut checkpoint: CheckpointBuilder,
    mut port: RunPort,
    cancellation: CancellationToken,
    superseded: CancellationToken,
) -> RunFinish {
    let run_id = prepared.run_id.clone();
    let conversation_id = prepared.conversation_id.clone();
    // The native agent cannot take tool results or injected messages
    // mid-turn: closing commands makes deliveries answer RunEnded so the
    // runtime stashes them for the next turn instead of losing them.
    port.commands.close();
    let finish = |f: TransportFinish| {
        port.phase.finish();
        RunFinish::Transport(f)
    };

    let claimed = match store.claim_run(&prepared).await {
        Ok(claimed) => claimed,
        Err(error) => {
            let _ = store
                .finish_run(
                    &run_id,
                    RunStatus::Failed,
                    None,
                    Some(("store", &error.to_string())),
                )
                .await;
            return finish(TransportFinish::Failed(error));
        }
    };
    let prior_checkpoint_id = claimed.head_checkpoint_id;
    let mut prompt = turn_prompt(&prepared, &context);
    let lease = async {
        if prompt.is_empty() {
            return Err(Error::Protocol(
                "Cursor native-agent turn has no user input".into(),
            ));
        }
        let request = AgentSessionRequest {
            conversation_id: conversation_id.to_string(),
            cwd: plan.cwd.clone(),
            additional_dirs: plan.additional_dirs.clone(),
            model_id: plan.model_id.clone(),
            effort: plan.effort.clone(),
            mode: plan.mode,
            binary_request: plan.binary_request.clone(),
            mcp_servers: plan
                .bridge
                .as_ref()
                .map(|endpoint| vec![endpoint.config.clone()])
                .unwrap_or_default(),
        };
        plan.manager
            .lease(request)
            .await?
            .begin_turn(prior_checkpoint_id)
            .await
    };
    let lease = tokio::select! {
        biased;
        _ = superseded.cancelled() => Err(Error::Cancelled),
        _ = cancellation.cancelled() => Err(Error::Cancelled),
        session = lease => session,
    };
    let mut checkpoint_id = prior_checkpoint_id;
    for message in &prepared.initial_messages {
        match store
            .append_message_once(&conversation_id, &run_id, checkpoint_id, message)
            .await
        {
            Ok((next, _)) => checkpoint_id = next,
            Err(error) => {
                let _ = store
                    .finish_run(
                        &run_id,
                        RunStatus::Failed,
                        None,
                        Some(("store", &error.to_string())),
                    )
                    .await;
                return finish(TransportFinish::Failed(error));
            }
        }
    }

    let session = match lease {
        Ok(session) => session,
        Err(Error::Cancelled) => {
            let _ = store
                .finish_run(&run_id, RunStatus::Cancelled, None, None)
                .await;
            return finish(TransportFinish::Cancelled);
        }
        Err(error) => {
            let _ = store
                .finish_run(
                    &run_id,
                    RunStatus::Failed,
                    None,
                    Some((error_category(&error), &error.to_string())),
                )
                .await;
            return finish(TransportFinish::Failed(error));
        }
    };

    {
        let (unseen, returning) = session.handoff();
        if acp::handoff::has_conversational_content(unseen) {
            let handoff_dir = plan.manager.gemini_dir().join("handoff");
            let transcript =
                acp::handoff::write_transcript(&handoff_dir, conversation_id.as_str(), unseen);
            if let Some(reminder) =
                acp::handoff::byok_to_acp_reminder(unseen, returning, transcript.as_deref())
            {
                prompt.insert(0, json!({"type": "text", "text": reminder}));
                let _ = handle.emit(&events::server_interaction(
                    pb::interaction_update::Message::TextDelta(pb::TextDeltaUpdate {
                        text: acp::handoff::NOTICE_TO_ACP.into(),
                        is_server_notice: true,
                    }),
                ));
            }
        }
    }

    let provider_call_index = match store.begin_provider_call(&run_id).await {
        Ok(index) => index,
        Err(error) => return finish(TransportFinish::Failed(error)),
    };
    let call_id = format!("{run_id}:{provider_call_index}");
    let recorder = match CallRecorder::start(
        store.clone(),
        NewLlmCall {
            call_id: call_id.clone(),
            run_id: run_id.to_string(),
            conversation_id: conversation_id.to_string(),
            provider_call_index: provider_call_index.min(i64::MAX as u64) as i64,
            model_hash: plan.model_hash.clone(),
            provider_type: ProviderType::Acp,
            provider_url: acp::PROVIDER_URL.into(),
            request_type: ProviderType::Acp,
            request_url: format!("{}/agent", acp::PROVIDER_URL),
            model_id: plan.model_id.clone(),
            display_name: plan.display_name.clone(),
            reasoning_effort: plan.effort.clone(),
            fast: false,
            message_count: prepared.initial_messages.len(),
            tool_count: 0,
            detailed: false,
        },
    )
    .await
    {
        Ok(recorder) => recorder,
        Err(error) => return finish(TransportFinish::Failed(error)),
    };
    let _ = recorder
        .request(
            json!({
                "x-acp-transport": "stdio-jsonrpc",
                "x-acp-method": "session/prompt",
                "x-acp-session": session.session_id(),
                "x-acp-model": plan.model_id,
            }),
            &json!({"sessionId": session.session_id(), "prompt": prompt}),
        )
        .await;
    let _ = recorder
        .event(&ModelEvent::Start {
            model_call_id: call_id.clone(),
        })
        .await;

    let mut turn = NativeTurn {
        handle: handle.clone(),
        recorder: recorder.clone(),
        model_call_id: call_id,
        presentation: StepBuffer::default(),
        thinking_started: None,
        text_open: false,
        saw_tool: false,
        response_text: String::new(),
        response_thinking: String::new(),
        turn_usage: None,
        context_tokens: None,
        cards: HashMap::new(),
        next_card: 0,
        plan_step_recorded: false,
    };
    // The agent can finish before Cursor acknowledges the checkpoint. The lease
    // remains dirty and cancellable until both sides have settled the same turn.
    let execute = async {
        let (stop_reason, usage) = turn.drive(&session, prompt).await?;
        if let Some(usage) = usage {
            match turn.turn_usage.as_mut() {
                Some(total) => *total += usage,
                None => turn.turn_usage = Some(usage),
            }
            let _ = recorder.usage(usage).await;
        }
        drop(plan.bridge.take());
        turn.settle(
            &mut checkpoint,
            &store,
            &conversation_id,
            &run_id,
            &mut checkpoint_id,
            context.mode,
        )
        .await?;
        Ok(stop_reason)
    };
    let outcome = tokio::select! {
        biased;
        _ = superseded.cancelled() => {
            cancellation.cancel();
            Err(Error::Cancelled)
        }
        _ = cancellation.cancelled() => Err(Error::Cancelled),
        outcome = execute => outcome,
    };
    match outcome {
        Err(Error::Cancelled) => {
            session.cancel().await;
            let _ = recorder.cancelled().await;
            let _ = store
                .finish_run(&run_id, RunStatus::Cancelled, turn.turn_usage, None)
                .await;
            finish(TransportFinish::Cancelled)
        }
        Err(error) => {
            session.cancel().await;
            let _ = recorder.failed(&error).await;
            let _ = store
                .finish_run(
                    &run_id,
                    RunStatus::Failed,
                    turn.turn_usage,
                    Some((error_category(&error), &error.to_string())),
                )
                .await;
            finish(TransportFinish::Failed(error))
        }
        Ok(stop_reason) => {
            let reason = if stop_reason.as_deref() == Some("max_tokens") {
                FinishReason::Length
            } else if turn.saw_tool {
                FinishReason::ToolUse
            } else {
                FinishReason::Stop
            };
            let _ = recorder.completed(reason).await;
            match store
                .finish_run(&run_id, RunStatus::Completed, turn.turn_usage, None)
                .await
            {
                Ok(true) => match session.mark_synced(checkpoint_id).await {
                    Ok(()) => finish(TransportFinish::Success),
                    Err(error) => finish(TransportFinish::Failed(error)),
                },
                Ok(false) => finish(TransportFinish::Cancelled),
                Err(error) => finish(TransportFinish::Failed(error)),
            }
        }
    }
}

/// One turn's Cursor-facing state while the agent streams.
struct NativeTurn {
    handle: TransportHandle,
    recorder: CallRecorder,
    model_call_id: String,
    presentation: StepBuffer,
    /// When the open thinking block started, for its completed duration.
    thinking_started: Option<Instant>,
    /// First text delta opens the TextStart/TextEnd pair for the call record.
    text_open: bool,
    saw_tool: bool,
    response_text: String,
    response_thinking: String,
    turn_usage: Option<Usage>,
    context_tokens: Option<u64>,
    /// Cards by agy `toolCallId`; the plan card keeps the reserved id below.
    cards: HashMap<String, NativeCard>,
    next_card: usize,
    plan_step_recorded: bool,
}

struct NativeCard {
    call: ToolCall,
    started_at_ms: u64,
    emitted: bool,
    completed: bool,
    /// The last merged agent update, for the completed card's fields.
    latest: AgentToolCall,
}

const PLAN_CALL_ID: &str = "acp-plan";

impl NativeTurn {
    async fn drive(
        &mut self,
        session: &acp::AgentSession,
        prompt: Vec<Value>,
    ) -> Result<(Option<String>, Option<Usage>)> {
        let (events, mut incoming) = mpsc::unbounded_channel::<AgentEvent>();
        let mut turn = std::pin::pin!(session.run_turn(prompt, &events));
        let result = loop {
            tokio::select! {
                biased;
                result = &mut turn => break result,
                event = incoming.recv() => {
                    let Some(event) = event else { continue };
                    self.agent_event(event).await?;
                }
            }
        };
        // `run_turn` drains trailing notifications into `events` right before
        // returning; biased select above can observe `turn` ready first, so
        // finish draining `incoming` before closing open cards.
        while let Ok(event) = incoming.try_recv() {
            self.agent_event(event).await?;
        }
        match result {
            Ok(result) if result["stopReason"] == "cancelled" => Err(Error::Cancelled),
            Ok(result) => {
                let usage = result.get("usage").map(acp::acp_usage);
                let stop_reason = result
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.finish_open_cards("the turn ended").await?;
                Ok((stop_reason, usage))
            }
            Err(error) => {
                let _ = self.finish_open_cards("the turn ended with an error").await;
                Err(error)
            }
        }
    }

    /// Commits the assistant message, records context tokens and publishes
    /// the settled checkpoint, then emits `turn_ended`.
    async fn settle(
        &mut self,
        checkpoint: &mut CheckpointBuilder,
        store: &Store,
        conversation_id: &crate::model::ConversationId,
        run_id: &crate::model::RunId,
        checkpoint_id: &mut crate::model::CheckpointId,
        mode: i32,
    ) -> Result<()> {
        self.close_thinking().await?;
        if self.text_open {
            let _ = self.recorder.event(&ModelEvent::TextEnd).await;
            self.text_open = false;
        }
        self.presentation.finish_model_attempt();
        let mut assistant_text = std::mem::take(&mut self.response_text);
        if let Some(summary) = self.native_tools_summary() {
            if !assistant_text.is_empty() {
                assistant_text.push_str("\n\n");
            }
            assistant_text.push_str(&summary);
        }
        let assistant = CanonicalMessage {
            message_id: format!("{run_id}:assistant:acp"),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: assistant_text,
                thinking: std::mem::take(&mut self.response_thinking),
                tool_round_id: None,
                replay_state: None,
                tool_calls: Vec::new(),
            },
            runtime_event_id: None,
        };
        *checkpoint_id = store
            .append_checkpoint(conversation_id, run_id, *checkpoint_id, &[assistant])
            .await?;
        checkpoint.record_context_tokens(self.context_tokens.or_else(|| {
            self.turn_usage
                .and_then(|usage| usage.measured_context_tokens())
        }));
        let messages = store.load_checkpoint_messages(*checkpoint_id).await?;
        let settled = checkpoint
            .settled(&messages, mode, &self.presentation.take())
            .await?;
        self.handle.emit(&events::turn_ended(self.turn_usage))?;
        checkpoint.publish(&self.handle, &settled).await?;
        Ok(())
    }

    fn native_tools_summary(&self) -> Option<String> {
        let mut ordered = self.cards.values().collect::<Vec<_>>();
        ordered.sort_by_key(|card| card.call.index);
        let rows: Vec<(&str, &str, String, String)> = ordered
            .into_iter()
            .map(|card| {
                let target = card
                    .latest
                    .path()
                    .or_else(|| {
                        (!card.latest.title.trim().is_empty()).then(|| card.latest.title.clone())
                    })
                    .unwrap_or_default();
                let output = card.latest.output();
                let status = if card.latest.status.is_empty() {
                    "completed"
                } else {
                    card.latest.status.as_str()
                };
                (card.call.name.as_str(), status, target, output)
            })
            .collect();
        acp::handoff::native_tools_summary(&rows)
    }

    async fn agent_event(&mut self, event: AgentEvent) -> Result<()> {
        match event {
            AgentEvent::ThinkingDelta(delta) => {
                self.response_thinking.push_str(&delta);
                if self.thinking_started.is_none() {
                    self.thinking_started = Some(Instant::now());
                    self.recorder.event(&ModelEvent::ThinkingStart).await?;
                }
                self.presentation.thinking_delta(&delta);
                self.handle.emit(&events::server_interaction(
                    pb::interaction_update::Message::ThinkingDelta(pb::ThinkingDeltaUpdate {
                        text: delta.clone(),
                        thinking_style: Some(pb::ThinkingStyle::Default as i32),
                    }),
                ))?;
                self.recorder
                    .event(&ModelEvent::ThinkingDelta(delta))
                    .await?;
            }
            AgentEvent::TextDelta(delta) => {
                self.close_thinking().await?;
                if !self.text_open {
                    self.text_open = true;
                    self.recorder.event(&ModelEvent::TextStart).await?;
                }
                self.response_text.push_str(&delta);
                self.presentation.text_delta(&delta);
                self.handle.emit(&events::server_interaction(
                    pb::interaction_update::Message::TextDelta(pb::TextDeltaUpdate {
                        text: delta.clone(),
                        is_server_notice: false,
                    }),
                ))?;
                self.recorder.event(&ModelEvent::TextDelta(delta)).await?;
            }
            AgentEvent::ToolCall(call) => {
                // Calls into the `grok_build` loopback MCP server are rendered
                // natively by `grok_build::Bridge` (Task, MCP, DevTools cards);
                // skip agy's wrapper card so the UI does not show duplicates.
                if !call.name.starts_with("mcp_grok_build_") {
                    self.tool_call(*call).await?;
                }
            }
            AgentEvent::Plan(todos) => self.plan(todos).await?,
            AgentEvent::ContextUsage { used, .. } => {
                self.context_tokens = Some(used);
            }
        }
        Ok(())
    }

    /// Closes the open thinking block before any non-thought update.
    async fn close_thinking(&mut self) -> Result<()> {
        let Some(started) = self.thinking_started.take() else {
            return Ok(());
        };
        let duration = started.elapsed();
        self.presentation.finish_thinking(duration);
        self.recorder.event(&ModelEvent::ThinkingEnd).await?;
        self.handle.emit(&events::thinking_completed(duration))
    }

    /// One `tool_call`/`tool_call_update`: emit the card once it is first
    /// seen, complete it when the agent reports a terminal status.
    async fn tool_call(&mut self, call: AgentToolCall) -> Result<()> {
        self.close_thinking().await?;
        if self.text_open {
            let _ = self.recorder.event(&ModelEvent::TextEnd).await;
            self.text_open = false;
        }
        self.saw_tool = true;
        {
            let entry = self.cards.entry(call.id.clone()).or_insert_with(|| {
                let index = self.next_card;
                self.next_card += 1;
                NativeCard {
                    call: ToolCall {
                        index,
                        call_id: call.id.clone(),
                        model_call_id: self.model_call_id.clone(),
                        name: card_name(&call),
                        arguments_text: call.raw_input.to_string(),
                        arguments: call.raw_input.clone(),
                        argument_error: None,
                    },
                    started_at_ms: now_ms(),
                    emitted: false,
                    completed: false,
                    latest: call.clone(),
                }
            });
            entry.latest = call.clone();
            entry.call.arguments = call.raw_input.clone();
        }
        // Re-borrow after bookkeeping: emit_completed needs &mut self, so the
        // card state snapshots out of the map first.
        let snapshot = self.cards.get(&call.id).expect("inserted above");
        let (started, emitted, completed, call_state, latest) = (
            snapshot.started_at_ms,
            snapshot.emitted,
            snapshot.completed,
            snapshot.call.clone(),
            snapshot.latest.clone(),
        );
        if !emitted {
            self.cards.get_mut(&call.id).expect("above").emitted = true;
            self.recorder
                .event(&ModelEvent::ToolCallStart {
                    index: call_state.index,
                    call_id: call_state.call_id.clone(),
                    name: call_state.name.clone(),
                })
                .await?;
            if !latest.raw_input.is_null() {
                self.recorder
                    .event(&ModelEvent::ToolCallArgumentsDelta {
                        index: call_state.index,
                        delta: latest.raw_input.to_string(),
                    })
                    .await?;
            }
            self.handle.emit(&events::server_interaction(
                pb::interaction_update::Message::ToolCallStarted(pb::ToolCallStartedUpdate {
                    call_id: call_state.call_id.clone(),
                    tool_call: Some(pb::ToolCall {
                        hook_additional_contexts: Vec::new(),
                        tool_call_id: Some(call_state.call_id.clone()),
                        started_at_ms: Some(started),
                        completed_at_ms: None,
                        tool: Some(card_tool(&latest, false)),
                    }),
                    model_call_id: self.model_call_id.clone(),
                }),
            ))?;
        }
        if latest.terminal() && !completed {
            self.cards.get_mut(&call.id).expect("above").completed = true;
            self.recorder
                .event(&ModelEvent::ToolCallEnd {
                    index: call_state.index,
                })
                .await?;
            self.emit_completed(&call_state, &latest, started, true)
                .await?;
        }
        Ok(())
    }

    /// agy's `plan` update as an UpdateTodos card: one card, updated in place.
    async fn plan(&mut self, todos: Vec<acp::AgentTodo>) -> Result<()> {
        self.saw_tool = true;
        let call = AgentToolCall {
            id: PLAN_CALL_ID.into(),
            name: "update_steps".into(),
            kind: "update_steps".into(),
            title: String::new(),
            status: "completed".into(),
            raw_input: json!({
                "steps": todos
                    .iter()
                    .map(|todo| json!({"title": todo.content, "status": todo.status}))
                    .collect::<Vec<_>>()
            }),
            raw_output: None,
            content: Vec::new(),
            locations: Vec::new(),
        };
        {
            let entry = self
                .cards
                .entry(PLAN_CALL_ID.to_owned())
                .or_insert_with(|| {
                    let index = self.next_card;
                    self.next_card += 1;
                    NativeCard {
                        call: ToolCall {
                            index,
                            call_id: PLAN_CALL_ID.into(),
                            model_call_id: self.model_call_id.clone(),
                            name: "update_steps".into(),
                            arguments_text: String::new(),
                            arguments: Value::Null,
                            argument_error: None,
                        },
                        started_at_ms: now_ms(),
                        emitted: false,
                        completed: true,
                        latest: call.clone(),
                    }
                });
            entry.latest = call.clone();
            entry.call.arguments = call.raw_input.clone();
            entry.call.arguments_text = call.raw_input.to_string();
        }
        let snapshot = self.cards.get(PLAN_CALL_ID).expect("inserted above");
        let (started, emitted, call_state, latest) = (
            snapshot.started_at_ms,
            snapshot.emitted,
            snapshot.call.clone(),
            snapshot.latest.clone(),
        );
        if !emitted {
            self.cards.get_mut(PLAN_CALL_ID).expect("above").emitted = true;
            self.handle.emit(&events::server_interaction(
                pb::interaction_update::Message::ToolCallStarted(pb::ToolCallStartedUpdate {
                    call_id: PLAN_CALL_ID.into(),
                    tool_call: Some(pb::ToolCall {
                        hook_additional_contexts: Vec::new(),
                        tool_call_id: Some(PLAN_CALL_ID.into()),
                        started_at_ms: Some(started),
                        completed_at_ms: None,
                        tool: Some(card_tool(&latest, false)),
                    }),
                    model_call_id: self.model_call_id.clone(),
                }),
            ))?;
        }
        // Repeated plan updates re-emit the completed card; the checkpoint
        // step is recorded once so history holds a single todos card.
        let record_step = !self.plan_step_recorded;
        self.plan_step_recorded = true;
        self.emit_completed(&call_state, &latest, started, record_step)
            .await
    }

    /// Cards still open when the turn ends are reported finished, so Cursor
    /// never shows a spinner under a completed turn.
    async fn finish_open_cards(&mut self, reason: &str) -> Result<()> {
        let open = self
            .cards
            .values()
            .filter(|card| card.emitted && !card.completed)
            .map(|card| (card.call.clone(), card.started_at_ms, card.latest.clone()))
            .collect::<Vec<_>>();
        for (call_state, started, mut latest) in open {
            latest.status = "failed".into();
            if latest.raw_output.is_none() {
                latest.raw_output = Some(json!({"output": reason}));
            }
            self.emit_completed(&call_state, &latest, started, true)
                .await?;
        }
        Ok(())
    }

    async fn emit_completed(
        &mut self,
        call_state: &ToolCall,
        latest: &AgentToolCall,
        started_at_ms: u64,
        record_step: bool,
    ) -> Result<()> {
        let completion = ToolCompletion::new(
            call_state,
            started_at_ms,
            ToolResult {
                call_id: call_state.call_id.clone(),
                content: card_output(latest),
                is_error: latest.status != "completed",
                parts: Vec::new(),
                image: None,
            },
            card_tool(latest, true),
        );
        self.handle
            .emit(&codec::tool_completed(call_state, &completion))?;
        if record_step {
            self.presentation.tool_completed(&completion);
        }
        Ok(())
    }
}

/// The card's BYOK name: `update_steps` keeps its own so its todos render;
/// everything else is a display name only, since the arguments already carry
/// the real data.
fn card_name(call: &AgentToolCall) -> String {
    if call.name == "update_steps" {
        return call.name.clone();
    }
    match call.kind.as_str() {
        "read" => "acp_read".into(),
        "edit" => "acp_edit".into(),
        "execute" => "acp_execute".into(),
        "search" if call.name == "search_web" => "acp_web_search".into(),
        "search" => "acp_search".into(),
        "fetch" => "acp_fetch".into(),
        _ if !call.name.is_empty() => call.name.clone(),
        _ => "acp_tool".into(),
    }
}

/// What the completed card carries as its canonical result text.
fn card_output(call: &AgentToolCall) -> String {
    let output = call.output();
    if !output.is_empty() {
        return output;
    }
    match call.status.as_str() {
        "completed" => call.title.clone(),
        "cancelled" => "Cancelled".into(),
        _ => "Failed".into(),
    }
}

/// The Cursor tool card for an agent tool call, by `kind` as the official
/// client reports it (with `name` breaking the `search_web` tie).
fn card_tool(call: &AgentToolCall, completed: bool) -> pb::tool_call::Tool {
    use pb::tool_call::Tool;
    let failed = call.status != "completed" && call.terminal();
    if call.name == "update_steps" {
        let todos = todos_of(call);
        return Tool::UpdateTodosToolCall(pb::UpdateTodosToolCall {
            args: Some(pb::UpdateTodosArgs {
                todos: todos.clone(),
                merge: false,
            }),
            result: completed.then(|| pb::UpdateTodosResult {
                result: Some(pb::update_todos_result::Result::Success(
                    pb::UpdateTodosSuccess {
                        total_count: todos.len().min(i32::MAX as usize) as i32,
                        todos,
                        was_merge: false,
                    },
                )),
            }),
        });
    }
    match call.kind.as_str() {
        "read" => Tool::ReadToolCall(pb::ReadToolCall {
            args: Some(pb::ReadToolArgs {
                path: call.path().unwrap_or_default(),
                offset: call
                    .raw_input
                    .get("offset")
                    .or_else(|| call.raw_input.get("Offset"))
                    .and_then(Value::as_i64)
                    .map(|offset| offset as i32),
                limit: call
                    .raw_input
                    .get("limit")
                    .or_else(|| call.raw_input.get("Limit"))
                    .and_then(Value::as_i64)
                    .map(|limit| limit as i32),
                include_line_numbers: None,
            }),
            result: completed.then(|| pb::ReadToolResult {
                result: Some(if failed {
                    pb::read_tool_result::Result::Error(pb::ReadToolError {
                        error_message: call.output(),
                    })
                } else {
                    pb::read_tool_result::Result::Success(pb::ReadToolSuccess {
                        is_empty: false,
                        exceeded_limit: false,
                        total_lines: call.output().lines().count().min(u32::MAX as usize) as u32,
                        file_size: 0,
                        path: call.path().unwrap_or_default(),
                        read_range: None,
                        include_line_numbers: None,
                        related_cursor_rule_paths: Vec::new(),
                        related_cursor_rules: Vec::new(),
                        output: Some(pb::read_tool_success::Output::Content(call.output())),
                    })
                }),
            }),
        }),
        "edit" => {
            let (path, old_text, new_text) = call
                .diff()
                .unwrap_or_else(|| (call.path().unwrap_or_default(), None, String::new()));
            Tool::EditToolCall(pb::EditToolCall {
                args: Some(pb::EditArgs {
                    path: path.clone(),
                    stream_content: Some(new_text.clone()),
                }),
                result: completed.then(|| pb::EditResult {
                    result: Some(if failed {
                        pb::edit_result::Result::Error(pb::EditError {
                            path: path.clone(),
                            error: call.output(),
                            model_visible_error: None,
                        })
                    } else {
                        pb::edit_result::Result::Success(pb::EditSuccess {
                            path,
                            lines_added: Some(new_text.lines().count() as i32),
                            lines_removed: Some(
                                old_text.as_deref().unwrap_or_default().lines().count() as i32,
                            ),
                            diff_string: old_text.map(|old| {
                                format!("<<<<<<< old\n{old}\n=======\n{new_text}\n>>>>>>> new")
                            }),
                            before_full_file_content: None,
                            after_full_file_content: new_text,
                            message: None,
                        })
                    }),
                }),
            })
        }
        "execute" => {
            let command = call
                .raw_input
                .get("CommandLine")
                .or_else(|| call.raw_input.get("command"))
                .or_else(|| call.raw_input.get("Command"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| call.title.clone());
            Tool::ShellToolCall(pb::ShellToolCall {
                args: Some(pb::ShellArgs {
                    command: command.clone(),
                    tool_call_id: call.id.clone(),
                    description: (!call.title.is_empty()).then(|| call.title.clone()),
                    ..Default::default()
                }),
                result: completed.then(|| pb::ShellResult {
                    result: Some(if failed {
                        pb::shell_result::Result::SpawnError(pb::ShellSpawnError {
                            command,
                            working_directory: String::new(),
                            error: call.output(),
                        })
                    } else {
                        let exit_code = call
                            .raw_output
                            .as_ref()
                            .and_then(|output| {
                                output.get("exit_code").or_else(|| output.get("exitCode"))
                            })
                            .and_then(Value::as_i64)
                            .unwrap_or(0) as i32;
                        pb::shell_result::Result::Success(pb::ShellSuccess {
                            command,
                            exit_code,
                            stdout: call.output(),
                            ..Default::default()
                        })
                    }),
                    ..Default::default()
                }),
                description: (!call.title.is_empty()).then(|| call.title.clone()),
            })
        }
        "search" if call.name == "search_web" => {
            let query = call
                .raw_input
                .get("query")
                .or_else(|| call.raw_input.get("Query"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| call.title.clone());
            Tool::WebSearchToolCall(pb::WebSearchToolCall {
                args: Some(pb::WebSearchArgs {
                    search_term: query,
                    tool_call_id: call.id.clone(),
                }),
                result: completed.then(|| pb::WebSearchResult {
                    result: Some(if failed {
                        pb::web_search_result::Result::Error(pb::WebSearchError {
                            error: call.output(),
                        })
                    } else {
                        pb::web_search_result::Result::Success(pb::WebSearchSuccess {
                            references: Vec::new(),
                        })
                    }),
                }),
            })
        }
        "search" => {
            let pattern = call
                .raw_input
                .get("Query")
                .or_else(|| call.raw_input.get("Pattern"))
                .or_else(|| call.raw_input.get("SearchPattern"))
                .or_else(|| call.raw_input.get("query"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| call.title.clone());
            let path = call
                .raw_input
                .get("SearchPath")
                .or_else(|| call.raw_input.get("DirectoryPath"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            Tool::GrepToolCall(pb::GrepToolCall {
                args: Some(pb::GrepArgs {
                    pattern: pattern.clone(),
                    path: path.clone(),
                    output_mode: Some("content".into()),
                    tool_call_id: call.id.clone(),
                    ..Default::default()
                }),
                result: completed.then(|| pb::GrepResult {
                    result: Some(if failed {
                        pb::grep_result::Result::Error(pb::GrepError {
                            error: call.output(),
                        })
                    } else {
                        pb::grep_result::Result::Success(pb::GrepSuccess {
                            pattern,
                            path: path.unwrap_or_default(),
                            output_mode: "content".into(),
                            workspace_results: Default::default(),
                            active_editor_result: None,
                        })
                    }),
                }),
            })
        }
        "fetch" => {
            let url = call
                .raw_input
                .get("Url")
                .or_else(|| call.raw_input.get("url"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Tool::WebFetchToolCall(pb::WebFetchToolCall {
                args: Some(pb::WebFetchArgs {
                    url: url.clone(),
                    tool_call_id: call.id.clone(),
                }),
                result: completed.then(|| pb::WebFetchResult {
                    result: Some(if failed {
                        pb::web_fetch_result::Result::Error(pb::WebFetchError {
                            url,
                            error: call.output(),
                        })
                    } else {
                        pb::web_fetch_result::Result::Success(pb::WebFetchSuccess {
                            url,
                            markdown: call.output(),
                            output_location: None,
                        })
                    }),
                }),
            })
        }
        // MCP calls and everything agy has no kind for kind-rendered card
        // render as an MCP card under the Antigravity provider id, so the
        // card shows the real name.
        _ => {
            let title = if call.title.is_empty() {
                call.name.clone()
            } else {
                call.title.clone()
            };
            Tool::McpToolCall(pb::McpToolCall {
                args: Some(pb::McpArgs {
                    name: if title.is_empty() {
                        call.name.clone()
                    } else {
                        title.clone()
                    },
                    tool_name: call.name.clone(),
                    provider_identifier: "antigravity".into(),
                    tool_call_id: call.id.clone(),
                    args: call
                        .raw_input
                        .as_object()
                        .map(|object| {
                            object
                                .iter()
                                .map(|(key, value)| (key.clone(), json_to_prost(value)))
                                .collect()
                        })
                        .unwrap_or_default(),
                    ..Default::default()
                }),
                result: completed.then(|| pb::McpToolResult {
                    result: Some(if failed {
                        pb::mcp_tool_result::Result::Error(pb::McpToolError {
                            error: call.output(),
                            read_tool_def_reminder: String::new(),
                        })
                    } else {
                        pb::mcp_tool_result::Result::Success(pb::McpSuccess {
                            content: vec![pb::McpToolResultContentItem {
                                content: Some(pb::mcp_tool_result_content_item::Content::Text(
                                    pb::McpTextContent {
                                        text: call.output(),
                                        output_location: None,
                                    },
                                )),
                            }],
                            is_error: false,
                            structured_content: None,
                        })
                    }),
                }),
                description: (!title.is_empty()).then_some(title),
            })
        }
    }
}

/// `update_steps` input (or a `plan` update rendered as one) as TodoItems.
fn todos_of(call: &AgentToolCall) -> Vec<pb::TodoItem> {
    let now = now_ms() as i64;
    call.raw_input
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, step)| {
            let content = step
                .get("title")
                .or_else(|| step.get("content"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            pb::TodoItem {
                id: format!("todo-{index}"),
                content,
                status: match step.get("status").and_then(Value::as_str) {
                    Some("in_progress") => pb::TodoStatus::InProgress as i32,
                    Some("done") | Some("completed") => pb::TodoStatus::Completed as i32,
                    Some("cancelled") => pb::TodoStatus::Cancelled as i32,
                    _ => pb::TodoStatus::Pending as i32,
                },
                created_at: now,
                updated_at: now,
                dependencies: Vec::new(),
            }
        })
        .collect()
}

fn json_to_prost(value: &Value) -> prost_types::Value {
    use prost_types::value::Kind;
    prost_types::Value {
        kind: Some(match value {
            Value::Null => Kind::NullValue(0),
            Value::Bool(value) => Kind::BoolValue(*value),
            Value::Number(value) => Kind::NumberValue(value.as_f64().unwrap_or_default()),
            Value::String(value) => Kind::StringValue(value.clone()),
            Value::Array(values) => Kind::ListValue(prost_types::ListValue {
                values: values.iter().map(json_to_prost).collect(),
            }),
            Value::Object(map) => Kind::StructValue(prost_types::Struct {
                fields: map
                    .iter()
                    .map(|(key, value)| (key.clone(), json_to_prost(value)))
                    .collect(),
            }),
        }),
    }
}

/// The ACP `session/prompt` blocks for this turn: the compiled runtime user
/// message's own parts — agy sees what the user wrote, not our prompt stack.
fn turn_prompt(prepared: &PreparedRun, context: &CursorRunContext) -> Vec<Value> {
    let user = prepared
        .initial_messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User && message.origin != Origin::Prompt);
    let mut blocks = Vec::new();
    if let Some(user) = user {
        if let MessageContent::Parts { parts } = &user.content {
            let mut image_count = 0u32;
            for part in parts {
                match part {
                    ContentPart::Text { text } => {
                        if !text.is_empty() {
                            blocks.push(json!({"type": "text", "text": text}));
                        }
                    }
                    ContentPart::Image { mime_type, data } => {
                        image_count += 1;
                        blocks.push(
                            json!({"type": "text", "text": format!("[Image #{image_count}]")}),
                        );
                        blocks.push(json!({
                            "type": "image",
                            "mimeType": mime_type,
                            "data": STANDARD.encode(data),
                        }));
                    }
                }
            }
        }
    }
    if blocks.is_empty() {
        if let Some(text) = context
            .turn_user
            .as_ref()
            .map(|user| user.text.trim())
            .filter(|text| !text.is_empty())
        {
            blocks.push(json!({"type": "text", "text": text}));
        }
    }
    if !blocks.is_empty() {
        if let Some(MessageContent::Parts { parts }) = prepared
            .initial_messages
            .iter()
            .rfind(|m| acp::handoff::is_project_context(m))
            .map(|m| &m.content)
        {
            blocks.splice(
                0..0,
                parts.iter().filter_map(|p| match p {
                    ContentPart::Text { text } => Some(json!({"type":"text","text":text})),
                    _ => None,
                }),
            );
        }
    }
    blocks
}

fn error_category(error: &Error) -> &'static str {
    match error {
        Error::Provider(_) | Error::ProviderRefusal(_) | Error::Http(_) => "provider",
        Error::Store(_)
        | Error::Database(_)
        | Error::Migration(_)
        | Error::MigrationTimeout { .. } => "store",
        _ => "protocol",
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cursor::tools::runtime::ExecContext,
        model::{CheckpointId, ConversationId, ModelSpec, PromptSpec, RunId, RunKind},
    };
    use futures_util::FutureExt;
    use std::collections::BTreeMap;

    async fn test_store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        (directory, store)
    }

    fn prepared(model_id: &str) -> PreparedRun {
        PreparedRun {
            run_id: RunId::from("run-1"),
            cursor_request_id: None,
            conversation_id: ConversationId::from("c-1"),
            kind: RunKind::Root,
            model: ModelSpec::new(model_id),
            prompt: PromptSpec {
                instructions: String::new(),
                tools: Vec::new(),
            },
            initial_messages: Vec::new(),
            action: RunAction::Start,
            base_checkpoint_id: CheckpointId(0),
        }
    }

    fn context(mode: i32, workspace: Option<&std::path::Path>) -> CursorRunContext {
        CursorRunContext {
            request_id: "req-1".into(),
            mode,
            turn_user: None,
            exec: ExecContext {
                workspace_location: WorkspaceLocation::Local,
                workspace_paths: workspace
                    .map(|dir| vec![dir.to_string_lossy().into_owned()])
                    .unwrap_or_default(),
                ..Default::default()
            },
            dynamic_tools: BTreeMap::new(),
            checkpoint_prompt: PromptSpec {
                instructions: String::new(),
                tools: Vec::new(),
            },
            compacting: false,
            background_completion: false,
            finished_subagents: Vec::new(),
        }
    }

    #[test]
    fn native_turn_sends_only_changed_project_rules_before_input() {
        for update in [Some("first rules"), None, Some("updated rules")] {
            let mut run = prepared("agy");
            run.initial_messages.push(CanonicalMessage::text(
                "system",
                Role::User,
                Origin::Prompt,
                "generic",
            ));
            if let Some(rule) = update {
                run.initial_messages.push(CanonicalMessage::text(
                    "request-context:event",
                    Role::User,
                    Origin::Prompt,
                    rule,
                ));
            }
            run.initial_messages.push(CanonicalMessage::text(
                "turn",
                Role::User,
                Origin::User,
                "question",
            ));
            let blocks = turn_prompt(&run, &context(0, None));
            let texts: Vec<_> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
            assert_eq!(
                texts,
                update.into_iter().chain(["question"]).collect::<Vec<_>>()
            );
        }
    }

    fn acp_catalog() -> acp::Catalog {
        acp::Catalog {
            binary_path: None,
            models: vec![acp::AcpModel {
                id: "gemini-3-pro".into(),
                name: None,
                efforts: vec!["high".into()],
                context_window: None,
                supports_images: true,
            }],
            disabled: Default::default(),
            aliases: Default::default(),
            group_name: None,
            native_agent: true,
        }
    }

    fn agent_manager(store: &Store) -> Arc<acp::AcpAgentManager> {
        Arc::new(acp::AcpAgentManager::with_spawner(
            store.clone(),
            std::env::temp_dir().join("byok-test-gemini"),
            Arc::new(|_| {
                async move { Err(Error::Provider("no spawner in gate tests".into())) }.boxed()
            }),
        ))
    }

    #[tokio::test]
    async fn ssh_workspace_never_leases_a_native_agent_even_when_desktop_paths_collide() {
        let (dir, store) = test_store().await;
        let remote = tempfile::tempdir().unwrap();
        let desktop = dir.path().join("project");
        let remote_only = remote.path().join("remote-only");
        std::fs::create_dir(&desktop).unwrap();
        let manager = agent_manager(&store);
        let catalog = acp_catalog();
        let model = prepared(&catalog.configurations().next().unwrap().model_hash);
        store.save_acp_catalog(Some(&catalog)).await.unwrap();

        for roots in [vec![&desktop], vec![&remote_only, &desktop]] {
            let mut run = context(pb::AgentMode::Agent as i32, None);
            run.exec.workspace_paths = roots.iter().map(|p| p.display().to_string()).collect();
            for location in [
                WorkspaceLocation::Ssh("remote".into()),
                WorkspaceLocation::Unknown,
            ] {
                run.exec.workspace_location = location;
                assert!(
                    native_plan(
                        &Default::default(),
                        &model,
                        &run,
                        &store,
                        Some(&manager),
                        false,
                        None
                    )
                    .await
                    .is_none(),
                    "unverified desktop roots {roots:?} must stay on the proxy"
                );
            }
        }
    }

    /// Native mode gates on: acp- model + catalog flag + local workspace dir.
    /// A remote workspace or a disabled flag must fall back to the engine.
    #[tokio::test]
    async fn native_plan_gates_on_workspace_and_flag() {
        let (dir, store) = test_store().await;
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let manager = agent_manager(&store);
        let request = pb::AgentRunRequest::default();
        let hash = acp_catalog().configurations().next().unwrap().model_hash;

        store.save_acp_catalog(Some(&acp_catalog())).await.unwrap();

        // No manager -> no native plan even when everything else qualifies.
        assert!(native_plan(
            &request,
            &prepared(&hash),
            &context(pb::AgentMode::Agent as i32, Some(&workspace)),
            &store,
            None,
            false,
            None,
        )
        .await
        .is_none());

        let plan = native_plan(
            &request,
            &prepared(&hash),
            &context(pb::AgentMode::Agent as i32, Some(&workspace)),
            &store,
            Some(&manager),
            false,
            None,
        )
        .await
        .expect("local workspace + flag on must plan natively");
        assert_eq!(plan.model_id, "gemini-3-pro");
        assert_eq!(plan.mode, "auto");
        assert_eq!(plan.cwd, workspace);

        // Ask/Plan modes map to agy's plan mode.
        let plan = native_plan(
            &request,
            &prepared(&hash),
            &context(pb::AgentMode::Plan as i32, Some(&workspace)),
            &store,
            Some(&manager),
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(plan.mode, "plan");

        // A non-local workspace string stays on the engine.
        assert!(native_plan(
            &request,
            &prepared(&hash),
            &context(pb::AgentMode::Agent as i32, None),
            &store,
            Some(&manager),
            false,
            None,
        )
        .await
        .is_none());
        assert!(native_plan(
            &request,
            &prepared(&hash),
            &context(
                pb::AgentMode::Agent as i32,
                Some(std::path::Path::new("/no/such/dir"))
            ),
            &store,
            Some(&manager),
            false,
            None,
        )
        .await
        .is_none());

        // native_agent=false forces the engine path.
        let mut catalog = acp_catalog();
        catalog.native_agent = false;
        store.save_acp_catalog(Some(&catalog)).await.unwrap();
        assert!(native_plan(
            &request,
            &prepared(&hash),
            &context(pb::AgentMode::Agent as i32, Some(&workspace)),
            &store,
            Some(&manager),
            false,
            None,
        )
        .await
        .is_none());

        // A non-acp model never plans natively either.
        assert!(native_plan(
            &request,
            &prepared("gpt-4o"),
            &context(pb::AgentMode::Agent as i32, Some(&workspace)),
            &store,
            Some(&manager),
            false,
            None,
        )
        .await
        .is_none());
    }

    struct NativeChat {
        dir: tempfile::TempDir,
        store: Store,
        manager: Arc<acp::AcpAgentManager>,
        wire: Arc<parking_lot::Mutex<Vec<Value>>>,
        held: CancellationToken,
    }

    impl NativeChat {
        async fn new() -> Self {
            let (dir, store) = test_store().await;
            let wire = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let held = CancellationToken::new();
            let manager = Self::peer(&store, dir.path(), &wire, &held);
            Self {
                dir,
                store,
                manager,
                wire,
                held,
            }
        }

        fn peer(
            store: &Store,
            dir: &std::path::Path,
            wire: &Arc<parking_lot::Mutex<Vec<Value>>>,
            held: &CancellationToken,
        ) -> Arc<acp::AcpAgentManager> {
            let (wire, held) = (wire.clone(), held.clone());
            Arc::new(acp::AcpAgentManager::with_test_peer(
                store.clone(),
                dir.join("gemini"),
                move |msg| {
                    wire.lock().push(msg.clone());
                    if msg["method"] == "session/prompt"
                        && msg["params"]["prompt"].as_array().unwrap().last().unwrap()["text"]
                            == "hold this prompt"
                    {
                        held.cancel();
                    }
                },
            ))
        }

        async fn restart(&mut self) {
            self.manager.shutdown().await;
            self.manager = Self::peer(&self.store, self.dir.path(), &self.wire, &self.held);
        }

        async fn head(&self) -> CheckpointId {
            self.store
                .ensure_conversation(&ConversationId::from("c-1"))
                .await
                .unwrap()
        }

        async fn turn(
            &self,
            base: CheckpointId,
            text: &str,
            cancel: CancellationToken,
        ) -> RunFinish {
            use crate::cursor::{
                protocol::connect,
                services::{blob_sync::BlobSynchronizer, observability::CursorTraceService},
                transport::OutputHub,
            };
            use prost::Message;

            let mut input = prepared("acp-test");
            let id = uuid::Uuid::new_v4().to_string();
            input.run_id = RunId::from(id.as_str());
            input.base_checkpoint_id = base;
            input.initial_messages = vec![CanonicalMessage::text(
                id.clone(),
                Role::User,
                Origin::User,
                text,
            )];
            let (port, _session, _handle) = crate::run::channel(input.run_id.clone(), 8);
            let (tx, _rx) = mpsc::channel(8);
            let handle = TransportHandle::new(
                id.clone(),
                tx,
                Arc::new(OutputHub::default()),
                CursorTraceService::new(self.store.clone()).recorder(&id),
            );
            let mut output = handle.subscribe();
            let checkpoint_cancel = cancel.clone();
            let sync = BlobSynchronizer::new(id, self.store.clone(), handle.clone());
            let checkpoint = CheckpointBuilder::new(self.store.clone(), sync.clone(), None, None);
            let plan = NativeRun {
                manager: self.manager.clone(),
                cwd: self.dir.path().into(),
                additional_dirs: Vec::new(),
                model_hash: input.model.model_id.clone(),
                model_id: "test".into(),
                display_name: "test".into(),
                effort: None,
                mode: "auto",
                binary_request: None,
                bridge: None,
            };
            let client = async {
                while let Some(frame) = output.recv().await {
                    for (_, bytes) in connect::decode_frames(&frame).unwrap() {
                        if let Some(pb::agent_server_message::Message::KvServerMessage(kv)) =
                            pb::AgentServerMessage::decode(bytes).unwrap().message
                        {
                            if text == "cancel while publishing" {
                                checkpoint_cancel.cancel();
                            }
                            sync.handle_client(pb::KvClientMessage {
                                id: kv.id,
                                message: Some(pb::kv_client_message::Message::SetBlobResult(
                                    Default::default(),
                                )),
                            })
                            .await
                            .unwrap();
                        }
                    }
                }
            };
            tokio::select! {
                result = run(plan, handle, input, context(0, Some(self.dir.path())), self.store.clone(), checkpoint, port, cancel, CancellationToken::new()) => result,
                _ = client => panic!("Cursor client closed before the native turn finished"),
                _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => panic!("native turn timed out"),
            }
        }

        async fn complete(&self, base: CheckpointId, text: &str) -> CheckpointId {
            let outcome = self.turn(base, text, CancellationToken::new()).await;
            assert!(
                matches!(outcome, RunFinish::Transport(TransportFinish::Success)),
                "{outcome:?}"
            );
            self.head().await
        }

        fn exchange(&self) -> (Vec<String>, Value) {
            let wire = std::mem::take(&mut *self.wire.lock());
            let opens = wire
                .iter()
                .filter_map(|m| m["method"].as_str())
                .filter(|method| matches!(*method, "session/new" | "session/resume"))
                .map(str::to_owned)
                .collect();
            let prompts: Vec<_> = wire
                .iter()
                .filter(|m| m["method"] == "session/prompt")
                .collect();
            assert_eq!(prompts.len(), 1);
            (opens, prompts[0]["params"].clone())
        }
    }

    fn byok_message(id: &str) -> CanonicalMessage {
        CanonicalMessage::text(id, Role::User, Origin::User, id)
    }

    #[tokio::test]
    async fn settled_native_sessions_send_only_the_unseen_suffix_warm_or_after_restart() {
        for cold in [false, true] {
            let mut chat = NativeChat::new().await;
            let head = chat.complete(chat.head().await, "settled topic").await;
            let (opens, first) = chat.exchange();
            assert_eq!(opens, ["session/new"]);
            let mut branch = chat.store.load_checkpoint_messages(head).await.unwrap();
            branch.push(byok_message("new BYOK turn"));
            let byok = chat
                .store
                .import_checkpoint(&ConversationId::from("c-1"), &branch)
                .await
                .unwrap();
            if cold {
                chat.restart().await;
            }
            chat.complete(byok, "next native turn").await;
            let (opens, next) = chat.exchange();
            assert_eq!(opens, if cold { vec!["session/resume"] } else { vec![] });
            assert_eq!(first["sessionId"], next["sessionId"]);
            let prompt = next["prompt"].to_string();
            assert!(prompt.contains("new BYOK turn") && prompt.contains("next native turn"));
            assert!(!prompt.contains("settled topic"));
        }
    }

    #[tokio::test]
    async fn rewind_and_checkpoint_replacement_open_a_new_native_session_with_only_the_active_branch(
    ) {
        for cold in [false, true] {
            for replace in [false, true] {
                let mut chat = NativeChat::new().await;
                let conversation = ConversationId::from("c-1");
                let kept = chat
                    .store
                    .import_checkpoint(&conversation, &[byok_message("retained before rewind")])
                    .await
                    .unwrap();
                let last = chat.complete(kept, "obsolete native turn").await;
                let (_, old) = chat.exchange();
                let active = if replace {
                    let mut compact = prepared("compressor");
                    compact.run_id = RunId::from("summarize");
                    compact.base_checkpoint_id = last;
                    chat.store.claim_run(&compact).await.unwrap();
                    let base = chat
                        .store
                        .replace_checkpoint(
                            &conversation,
                            &compact.run_id,
                            last,
                            &[byok_message("replacement summary")],
                        )
                        .await
                        .unwrap();
                    chat.store
                        .finish_run(&compact.run_id, RunStatus::Completed, None, None)
                        .await
                        .unwrap();
                    base
                } else {
                    kept
                };
                if cold {
                    chat.restart().await;
                }
                chat.complete(active, "continue current branch").await;
                let (opens, next) = chat.exchange();
                assert_eq!(opens, ["session/new"], "cold={cold}, replacement={replace}");
                assert_ne!(old["sessionId"], next["sessionId"]);
                let prompt = next["prompt"].to_string();
                assert!(prompt.contains("continue current branch"));
                assert_eq!(prompt.contains("replacement summary"), replace);
                assert_eq!(prompt.contains("retained before rewind"), !replace);
                assert!(!prompt.contains("obsolete native turn"));
            }
        }
    }

    #[tokio::test]
    async fn cancelled_or_unsettled_native_turn_is_never_resumed_on_retry() {
        for crash in [false, true] {
            let mut chat = NativeChat::new().await;
            let base = chat
                .complete(chat.head().await, "settled before interruption")
                .await;
            chat.exchange();
            let cancel = CancellationToken::new();
            {
                let pending = chat.turn(base, "hold this prompt", cancel.clone());
                tokio::pin!(pending);
                tokio::select! {
                    _ = chat.held.cancelled() => (),
                    outcome = &mut pending => panic!("pending prompt ended early: {outcome:?}"),
                }
                if !crash {
                    cancel.cancel();
                    assert!(matches!(
                        pending.await,
                        RunFinish::Transport(TransportFinish::Cancelled)
                    ));
                }
            }
            let (_, dirty) = chat.exchange();
            if crash {
                chat.restart().await;
            }
            chat.complete(base, "retry without abandoned input").await;
            let (opens, next) = chat.exchange();
            assert_eq!(opens, ["session/new"], "crash={crash}");
            assert_ne!(dirty["sessionId"], next["sessionId"]);
            let prompt = next["prompt"].to_string();
            assert!(prompt.contains("settled before interruption"));
            assert!(!prompt.contains("hold this prompt"));
        }
    }

    async fn check_cancelled_checkpoint(prompt: &str) {
        let mut chat = NativeChat::new().await;
        let base = chat.complete(chat.head().await, "settled").await;
        chat.exchange();
        let outcome = chat.turn(base, prompt, CancellationToken::new()).await;
        assert!(
            matches!(outcome, RunFinish::Transport(TransportFinish::Cancelled)),
            "{outcome:?}"
        );
        let (_, abandoned) = chat.exchange();
        chat.restart().await;
        chat.complete(base, "retry").await;
        let (opens, next) = chat.exchange();
        assert_eq!(opens, ["session/new"]);
        assert_ne!(next["sessionId"], abandoned["sessionId"]);
        let replay = next["prompt"].to_string();
        assert!(replay.contains("settled"));
        assert!(!replay.contains(prompt));
    }

    #[tokio::test]
    async fn agent_reported_cancellation_does_not_settle_the_session() {
        check_cancelled_checkpoint("agent cancelled").await;
    }

    #[tokio::test]
    async fn cancellation_during_checkpoint_publication_does_not_settle_the_session() {
        check_cancelled_checkpoint("cancel while publishing").await;
    }

    /// Agent tool calls render as the Cursor card matching their `kind`, with
    /// `search_web` broken out by name and unknown kinds as MCP cards.
    #[test]
    fn agent_tool_calls_map_to_cursor_cards() {
        use pb::tool_call::Tool;

        let call = |kind: &str, name: &str| AgentToolCall {
            id: "t-1".into(),
            name: name.into(),
            kind: kind.into(),
            title: "doing".into(),
            status: "completed".into(),
            raw_input: json!({"CommandLine": "ls"}),
            raw_output: None,
            content: Vec::new(),
            locations: vec!["/w/f.rs".into()],
        };
        assert!(matches!(
            card_tool(&call("read", "read_file"), true),
            Tool::ReadToolCall(_)
        ));
        assert!(matches!(
            card_tool(&call("edit", "write_file"), true),
            Tool::EditToolCall(_)
        ));
        assert!(matches!(
            card_tool(&call("execute", "run_command"), true),
            Tool::ShellToolCall(_)
        ));
        assert!(matches!(
            card_tool(&call("search", "search_web"), true),
            Tool::WebSearchToolCall(_)
        ));
        assert!(matches!(
            card_tool(&call("search", "grep"), true),
            Tool::GrepToolCall(_)
        ));
        assert!(matches!(
            card_tool(&call("fetch", "web_fetch"), true),
            Tool::WebFetchToolCall(_)
        ));
        match card_tool(&call("other", "browser_click"), true) {
            Tool::McpToolCall(mcp) => {
                assert_eq!(mcp.args.unwrap().provider_identifier, "antigravity");
            }
            _ => panic!("unknown kinds must render as MCP cards"),
        }
        let mut steps = call("update_steps", "update_steps");
        steps.raw_input = json!({"steps": [{"title": "do it", "status": "in_progress"}]});
        match card_tool(&steps, true) {
            Tool::UpdateTodosToolCall(todos) => {
                let args = todos.args.unwrap();
                assert_eq!(args.todos.len(), 1);
                assert_eq!(args.todos[0].status, pb::TodoStatus::InProgress as i32);
            }
            _ => panic!("update_steps must render as a todos card"),
        }
        // A failed call lands on the error variant of its card.
        let mut failed = call("execute", "run_command");
        failed.status = "failed".into();
        match card_tool(&failed, true) {
            Tool::ShellToolCall(shell) => assert!(matches!(
                shell.result.unwrap().result,
                Some(pb::shell_result::Result::SpawnError(_))
            )),
            _ => panic!("failed shell must produce a spawn-error card"),
        }
    }
}
