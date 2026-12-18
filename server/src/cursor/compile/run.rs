//! Compiles an AgentRunRequest into a PreparedRun.
use std::collections::BTreeMap;

use uuid::Uuid;

use crate::{
    cursor::prompting::{Mode, PromptCompiler},
    cursor::{
        checkpoint::messages,
        checkpoint::CheckpointBuilder,
        protocol::proto::agent::v1 as pb,
        services::blob_sync::BlobSynchronizer,
        services::context_sync::RequestContextSynchronizer,
        tools::{
            browser_bridge::BRIDGE,
            devtools,
            runtime::{ExecContext, McpRoutes, SubagentChoice, SubagentModel, WorkspaceLocation},
        },
    },
    model::{
        CanonicalMessage, ContentPart, ConversationId, MessageContent, Origin, PreparedRun,
        PromptSpec, Role, RunAction, RunId, RunKind,
    },
    store::{BlobId, Store},
    Error, Result,
};

use super::{break_messages, context, insert_messages, minimal, model};

struct ActionProjection {
    mode: i32,
    turn_user: Option<pb::UserMessage>,
    action_context: String,
    event_id: Option<String>,
    input_id: Option<String>,
    starts_turn: bool,
    compacting: bool,
    background_completion: bool,
    finished_subagents: Vec<pb::BackgroundTaskCompletion>,
}

pub struct CursorRunContext {
    pub request_id: String,
    pub mode: i32,
    pub turn_user: Option<pb::UserMessage>,
    pub exec: ExecContext,
    pub dynamic_tools: BTreeMap<String, pb::McpToolDefinition>,
    pub checkpoint_prompt: PromptSpec,
    pub compacting: bool,
    pub background_completion: bool,
    pub finished_subagents: Vec<pb::BackgroundTaskCompletion>,
}

pub(crate) struct PrepareDependencies<'a> {
    pub compiler: &'a PromptCompiler,
    pub store: &'a Store,
    pub checkpoint: &'a CheckpointBuilder,
    pub blob_sync: &'a BlobSynchronizer,
    pub context_sync: &'a RequestContextSynchronizer,
    pub local_rules_dir: Option<&'a std::path::Path>,
    pub plugins: Option<&'a crate::plugin::PluginRegistry>,
    /// The transport-level parent link. Cursor can drop `subagent_type_name`
    /// on a resume, where this is the only subagent identity left.
    pub subagent_identity: bool,
}

pub(crate) fn is_local_config_model_id(id: &str) -> bool {
    crate::model::is_manual_model_id(id)
        || id.starts_with(crate::provider::magpie::PREFIX)
        || id.starts_with(crate::provider::acp::PREFIX)
        || id.starts_with(crate::provider::pi::PREFIX)
}

pub(crate) async fn prepare(
    request_id: &str,
    request: &pb::AgentRunRequest,
    dependencies: PrepareDependencies<'_>,
) -> Result<(PreparedRun, CursorRunContext)> {
    let PrepareDependencies {
        compiler,
        store,
        checkpoint,
        blob_sync,
        context_sync,
        local_rules_dir,
        plugins,
        subagent_identity,
    } = dependencies;
    let mut model = model::requested_model(request)?;
    if let Some(configured_model) = store.configured_model(&model.model_id).await? {
        configured_model.configure(&mut model);
    } else if is_local_config_model_id(&model.model_id) {
        return Err(Error::Config(format!(
            "BYOK model is unavailable: {}. Select an available model.",
            model.model_id
        )));
    }
    // The tool only shows where it can run: with the channel's image model configured.
    model.supports_image_generation = store
        .magpie_catalog()
        .await?
        .and_then(|catalog| catalog.image_model)
        .is_some();
    checkpoint
        .import_prefetched(&request.pre_fetched_blobs)
        .await?;
    let conversation_id = ConversationId::new(
        request
            .conversation_id
            .clone()
            .unwrap_or_else(|| request_id.into()),
    );
    let run_id = execution_run_id(request_id);
    let mut base_messages = if request.conversation_state.is_some() {
        Some(
            checkpoint
                .hydrate_messages(request.conversation_state.as_ref())
                .await?,
        )
    } else {
        None
    };
    if let Some(trace) = blob_sync.trace() {
        let hydrated_messages = base_messages.as_deref().unwrap_or_default();
        let hydrated_images = hydrated_messages
            .iter()
            .map(|message| match &message.content {
                MessageContent::Parts { parts } => parts
                    .iter()
                    .filter(|part| matches!(part, ContentPart::Image { .. }))
                    .count(),
                _ => 0,
            })
            .sum::<usize>();
        let history = request
            .action
            .as_ref()
            .and_then(|action| action.action.as_ref())
            .and_then(|action| match action {
                pb::conversation_action::Action::UserMessageAction(action) => {
                    action.conversation_history.as_ref()
                }
                _ => None,
            });
        let summary = serde_json::json!({
            "checkpoint_root_count": request.conversation_state.as_ref().map_or(0, |state| state.root_prompt_messages_json.len()),
            "checkpoint_turn_count": request.conversation_state.as_ref().map_or(0, |state| state.turns.len()),
            "conversation_history_message_count": history.map_or(0, |history| history.messages.len()),
            "hydrated_message_count": hydrated_messages.len(),
            "hydrated_image_count": hydrated_images,
            "selected_source": "root_prompt_messages_json",
        });
        let encoded = serde_json::to_vec(&summary)?;
        trace.artifact("history_projection", "byok_server", &encoded, summary);
    }
    let mut request_context = context::hydrate(request, blob_sync, context_sync).await?;
    if let Some(rules_dir) = local_rules_dir {
        context::merge_local_rules(&mut request_context, rules_dir);
    }
    let ActionProjection {
        mode: mode_number,
        mut turn_user,
        action_context,
        mut event_id,
        input_id,
        starts_turn,
        compacting,
        background_completion,
        finished_subagents,
    } = action(request, checkpoint)?;
    let is_subagent = request.subagent_type_name.is_some() || subagent_identity;
    let mode = if is_subagent {
        Mode::Subagent
    } else {
        mode_from_proto(mode_number)?
    };
    let prior_prompt = base_messages
        .as_deref()
        .filter(|messages| !messages.is_empty())
        .map(prompt_root)
        .transpose()?;
    let minimal_mode = mode == Mode::Agent
        && match prior_prompt {
            // Resume and compaction still belong to the previous run's prompt profile.
            Some(prior) if !starts_turn || background_completion => {
                prior == compiler.instructions(Mode::Minimal)
            }
            _ => store.minimal_mode_enabled().await?,
        };
    let checkpoint_mode = if minimal_mode { Mode::Minimal } else { mode };
    let (dynamic, mcp_routes) = if minimal_mode {
        minimal::tools(request, &mut request_context, BRIDGE.connected().await)?
    } else {
        devtools::inject(&mut request_context);
        (
            context::dynamic_mcp(request, &request_context)?,
            context::meta_mcp_routes(&request_context),
        )
    };
    let subagent_model_overrides = if minimal_mode {
        Vec::new()
    } else {
        model::overrides(request)?
    };
    let subagents_disabled = minimal_mode
        || subagent_model_overrides
            .first()
            .is_some_and(|(_, selection)| {
                matches!(selection, crate::model::SubagentModelOverride::Disabled)
            });
    let mut checkpoint_prompt = compiler.prompt_spec(
        checkpoint_mode,
        &model,
        &dynamic
            .values()
            .map(|(_, definition)| definition.clone())
            .collect::<Vec<_>>(),
        request.suppress_subagent_progress_update_tool == Some(true),
    )?;
    if subagents_disabled {
        checkpoint_prompt.tools.retain(|tool| tool.name != "Task");
    }
    let semantic_search_enabled = store.semantic_search_enabled().await?;
    if !semantic_search_enabled {
        checkpoint_prompt
            .tools
            .retain(|tool| tool.name != "SemanticSearch");
    }
    // Compaction repeats the conversation's own prompt so its cached prefix is
    // read back instead of written again.
    let prompt = checkpoint_prompt.clone();
    let proposed_base_checkpoint_id = match base_messages.as_mut() {
        Some(messages) if !messages.is_empty() => {
            messages.retain(|message| {
                !(message.role == Role::System && message.origin == Origin::Prompt)
            });
            store.import_checkpoint(&conversation_id, messages).await?
        }
        Some(_) | None => store.ensure_conversation(&conversation_id).await?,
    };
    let missing_state_history = base_messages
        .as_ref()
        .is_none_or(|messages| messages.is_empty());
    if missing_state_history && store.history_pruned(&conversation_id).await? {
        if is_subagent {
            tracing::warn!(
                request_id = request_id,
                conversation_id = %conversation_id,
                "subagent run continues on pruned conversation history without conversation_state"
            );
        } else {
            return Err(Error::Protocol(format!(
                "conversation {conversation_id} history was pruned; start a new conversation in Cursor or resend conversation_state"
            )));
        }
    }
    let base_checkpoint_id = match input_id.as_deref() {
        Some(input_id) => {
            store
                .anchor_input(&conversation_id, input_id, proposed_base_checkpoint_id)
                .await?
        }
        None => proposed_base_checkpoint_id,
    };
    // A Run without a wire checkpoint (a subagent) still has a stored history;
    // the context must be diffed against it, or every turn re-appends what the
    // model has already seen.
    let stored_context_history;
    let context_history = if base_messages.is_none()
        && !compacting
        && !background_completion
        && (input_id.is_some() || event_id.is_some())
    {
        stored_context_history = store.load_checkpoint_messages(base_checkpoint_id).await?;
        stored_context_history.as_slice()
    } else {
        base_messages.as_deref().unwrap_or_default()
    };
    let mut projected_user_context = if input_id.is_some() && !compacting && !background_completion
    {
        break_messages::compile_request_context("identity", &request_context, context_history)?
    } else {
        None
    };
    if event_id.is_none() {
        if let (Some(input_id), Some(user)) = (input_id.as_deref(), turn_user.as_ref()) {
            event_id = Some(
                break_messages::user_event_id(
                    input_id,
                    checkpoint_mode,
                    user,
                    &request_context,
                    &action_context,
                    projected_user_context
                        .as_ref()
                        .map(|message| &message.content),
                    compiler,
                    blob_sync,
                )
                .await?,
            );
        }
    }
    let existing_runtime = match event_id.as_deref() {
        Some(event_id) => {
            store
                .message(&conversation_id, &format!("runtime:{event_id}"))
                .await?
        }
        _ => None,
    };
    let request_context_message = match event_id.as_deref() {
        Some(event_id) if !compacting && !background_completion => {
            let message_id = format!("request-context:{event_id}");
            match store.message(&conversation_id, &message_id).await? {
                Some(message) => Some(message),
                None if input_id.is_some() => projected_user_context.take().map(|mut message| {
                    message.message_id = message_id;
                    message
                }),
                None => break_messages::compile_request_context(
                    event_id,
                    &request_context,
                    context_history,
                )?,
            }
        }
        _ => None,
    };
    let mut initial_messages = if compacting {
        Vec::new()
    } else {
        match (turn_user.clone(), event_id) {
            (Some(mut user), Some(event_id)) if background_completion => {
                let (message, text) = match existing_runtime {
                    Some(message) => {
                        let text = runtime_message_text(&message)?;
                        (message, text)
                    }
                    None => {
                        break_messages::compile_background(
                            event_id,
                            &user,
                            &request_context,
                            &action_context,
                            blob_sync,
                        )
                        .await?
                    }
                };
                user.text = text;
                turn_user = Some(user);
                vec![message]
            }
            (Some(user), Some(event_id)) => {
                let runtime = match existing_runtime {
                    Some(message) => message,
                    None => {
                        break_messages::compile(
                            event_id,
                            checkpoint_mode,
                            &user,
                            &request_context,
                            &action_context,
                            compiler,
                            blob_sync,
                        )
                        .await?
                    }
                };
                request_context_message
                    .into_iter()
                    .chain(std::iter::once(runtime))
                    .collect()
            }
            (None, None) => Vec::new(),
            _ => {
                return Err(Error::Protocol(
                    "Cursor action has an incomplete runtime event".into(),
                ))
            }
        }
    };
    let (base_checkpoint_id, reused) = store
        .match_checkpoint_prefix(&conversation_id, base_checkpoint_id, &initial_messages)
        .await?;
    initial_messages.drain(..reused);
    let action = if compacting {
        RunAction::Compact
    } else if starts_turn {
        RunAction::Start
    } else {
        let pending_tool_round = match request
            .conversation_state
            .as_ref()
            .map(|state| state.pending_tool_calls.as_slice())
            .unwrap_or_default()
        {
            [] => None,
            [pending] => Some(messages::decode_pending(pending)?),
            pending => {
                return Err(Error::Protocol(format!(
                    "Cursor resume contains {} pending assistant messages",
                    pending.len()
                )))
            }
        };
        RunAction::Resume { pending_tool_round }
    };
    let subagents = if minimal_mode {
        Vec::new()
    } else {
        subagent_choices(store, plugins).await?
    };
    let exec = exec_context(
        request,
        &request_context,
        &conversation_id,
        &model.model_id,
        subagents_disabled,
        !semantic_search_enabled,
        is_subagent,
        &subagent_model_overrides,
        &subagents,
        composer_location(
            request,
            crate::local_app::account::state_db_path().ok().as_deref(),
        )
        .await,
        mcp_routes,
        minimal_mode,
    );
    Ok((
        PreparedRun {
            run_id,
            cursor_request_id: Some(request_id.into()),
            conversation_id,
            kind: RunKind::Root,
            model,
            prompt,
            initial_messages,
            action,
            base_checkpoint_id,
        },
        CursorRunContext {
            request_id: request_id.into(),
            mode: mode_number,
            turn_user,
            exec,
            dynamic_tools: dynamic
                .into_iter()
                .map(|(name, (wire, _))| (name, wire))
                .collect(),
            checkpoint_prompt,
            compacting,
            background_completion,
            finished_subagents,
        },
    ))
}

fn runtime_message_text(message: &CanonicalMessage) -> Result<String> {
    let MessageContent::Parts { parts } = &message.content else {
        return Err(Error::Protocol(
            "stored runtime message does not contain parts".into(),
        ));
    };
    let Some(ContentPart::Text { text }) = parts.first() else {
        return Err(Error::Protocol(
            "stored runtime message does not start with text".into(),
        ));
    };
    Ok(text.clone())
}

fn prompt_root(messages: &[CanonicalMessage]) -> Result<&str> {
    let prompts = messages
        .iter()
        .filter(|message| message.role == Role::System && message.origin == Origin::Prompt)
        .collect::<Vec<_>>();
    let [prompt] = prompts.as_slice() else {
        return Err(Error::Protocol(format!(
            "Cursor history contains {} system prompt roots",
            prompts.len()
        )));
    };
    let MessageContent::Parts { parts } = &prompt.content else {
        return Err(Error::Protocol(
            "Cursor system prompt root is not textual content".into(),
        ));
    };
    let [ContentPart::Text { text }] = parts.as_slice() else {
        return Err(Error::Protocol(
            "Cursor system prompt root is not one text part".into(),
        ));
    };
    Ok(text)
}

fn execution_run_id(request_id: &str) -> RunId {
    let execution_id = Uuid::new_v4().simple().to_string();
    RunId::new(format!("{request_id}:{}", &execution_id[..8]))
}

fn action(
    request: &pb::AgentRunRequest,
    checkpoint: &CheckpointBuilder,
) -> Result<ActionProjection> {
    let conversation_mode = request
        .conversation_state
        .as_ref()
        .and_then(|state| state.mode);
    let mode = conversation_mode.unwrap_or(pb::AgentMode::Agent as i32);
    let Some(action) = request
        .action
        .as_ref()
        .and_then(|action| action.action.as_ref())
    else {
        return Ok(ActionProjection {
            mode,
            turn_user: None,
            action_context: String::new(),
            event_id: None,
            input_id: None,
            starts_turn: false,
            compacting: false,
            background_completion: false,
            finished_subagents: Vec::new(),
        });
    };
    match action {
        pb::conversation_action::Action::UserMessageAction(action) => {
            let mut user = action.user_message.clone().ok_or_else(|| {
                Error::Protocol("Cursor user message action has no UserMessage".into())
            })?;
            if user.message_id.is_empty() {
                // Subagent kickoff actions arrive without a message id. Derive a
                // stable one so retries of the same action dedupe instead of failing.
                user.message_id = super::user_message_id(&user);
            }
            let mode = if user.mode == pb::AgentMode::Unspecified as i32 {
                conversation_mode.unwrap_or(user.mode)
            } else {
                user.mode
            };
            if user.text.trim() == "/summarize" {
                return Ok(ActionProjection {
                    mode,
                    turn_user: Some(user),
                    action_context: String::new(),
                    event_id: None,
                    input_id: None,
                    starts_turn: false,
                    compacting: true,
                    background_completion: false,
                    finished_subagents: Vec::new(),
                });
            }
            let mut context = action
                .prepend_user_messages
                .iter()
                .map(|message| message.text.trim())
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>();
            context.extend(
                user.subagent_system_reminder
                    .iter()
                    .filter(|text| !text.is_empty())
                    .cloned(),
            );
            let input_id = format!("cursor:user:{}", user.message_id);
            Ok(ActionProjection {
                mode,
                turn_user: Some(user),
                action_context: context.join("\n\n"),
                event_id: None,
                input_id: Some(input_id),
                starts_turn: true,
                compacting: false,
                background_completion: false,
                finished_subagents: Vec::new(),
            })
        }
        pb::conversation_action::Action::BackgroundTaskCompletionAction(action) => {
            let projection = insert_messages::project(action, mode, checkpoint.base_state())?;
            let event_id = projection.turn_user.message_id.clone();
            Ok(ActionProjection {
                mode,
                action_context: projection.context,
                event_id: Some(event_id),
                input_id: None,
                turn_user: Some(projection.turn_user),
                starts_turn: true,
                compacting: false,
                background_completion: true,
                finished_subagents: projection.finished_subagents,
            })
        }
        pb::conversation_action::Action::ExecutePlanAction(action) => execute_plan(action),
        pb::conversation_action::Action::SummarizeAction(_) => Ok(ActionProjection {
            mode,
            turn_user: None,
            action_context: String::new(),
            event_id: None,
            input_id: None,
            starts_turn: false,
            compacting: true,
            background_completion: false,
            finished_subagents: Vec::new(),
        }),
        _ => Ok(ActionProjection {
            mode,
            turn_user: None,
            action_context: String::new(),
            event_id: None,
            input_id: None,
            starts_turn: false,
            compacting: false,
            background_completion: false,
            finished_subagents: Vec::new(),
        }),
    }
}

fn execute_plan(action: &pb::ExecutePlanAction) -> Result<ActionProjection> {
    let plan = action
        .plan_file_content
        .as_deref()
        .or_else(|| action.plan.as_ref().map(|plan| plan.plan.as_str()))
        .filter(|plan| !plan.trim().is_empty())
        .ok_or_else(|| Error::Protocol("ExecutePlan is missing plan content".into()))?;
    let source = action
        .plan_file_uri
        .as_deref()
        .or(action.plan_file_path.as_deref())
        .filter(|source| !source.is_empty());
    let action_context = match source {
        Some(source) => {
            format!("<approved_plan>\n<plan_file>{source}</plan_file>\n{plan}\n</approved_plan>")
        }
        None => format!("<approved_plan>\n{plan}\n</approved_plan>"),
    };
    let identity = BlobId::digest(
        format!(
            "{}\0{}\0{}\0{}\0{}",
            action.execution_mode,
            action.plan_id.as_deref().unwrap_or_default(),
            action.kickoff_message_id.as_deref().unwrap_or_default(),
            source.unwrap_or_default(),
            plan,
        )
        .as_bytes(),
    )
    .to_base64();
    let event_id = format!("execute-plan:{identity}");
    Ok(ActionProjection {
        mode: action.execution_mode,
        turn_user: Some(pb::UserMessage {
            text: "Execute the approved plan.".into(),
            message_id: event_id.clone(),
            mode: action.execution_mode,
            ..Default::default()
        }),
        action_context,
        event_id: Some(event_id),
        input_id: None,
        starts_turn: true,
        compacting: false,
        background_completion: false,
        finished_subagents: Vec::new(),
    })
}

pub(super) fn mode_from_proto(mode: i32) -> Result<Mode> {
    let mode = pb::AgentMode::try_from(mode)
        .map_err(|_| Error::Protocol(format!("unknown Cursor agent mode: {mode}")))?;
    match mode {
        pb::AgentMode::Agent => Ok(Mode::Agent),
        pb::AgentMode::Ask => Ok(Mode::Ask),
        pb::AgentMode::Plan => Ok(Mode::Plan),
        pb::AgentMode::Debug => Ok(Mode::Debug),
        pb::AgentMode::Multitask => Ok(Mode::Multitask),
        mode => Err(Error::Protocol(format!(
            "unsupported Cursor agent mode: {}",
            mode.as_str_name()
        ))),
    }
}

/// Every configured model a Task `model` argument can resolve to: manual and
/// magpie models from the store plus plugin models. The upstream model never
/// sees the BYOK ids the subagent Run needs, so it names these by display name
/// or model id and `prepare_call` resolves back to `id`.
async fn subagent_choices(
    store: &Store,
    plugins: Option<&crate::plugin::PluginRegistry>,
) -> Result<Vec<SubagentChoice>> {
    let mut choices = store
        .configured_models()
        .await?
        .into_iter()
        .map(|model| SubagentChoice {
            id: model.model_hash,
            model_id: model.model_id,
            display_name: model.display_name,
        })
        .collect::<Vec<_>>();
    if let Some(plugins) = plugins {
        choices.extend(
            plugins
                .configured_models()
                .await
                .into_iter()
                .map(|model| SubagentChoice {
                    id: model.id,
                    model_id: model.model_id,
                    display_name: model.display_name,
                }),
        );
    }
    Ok(choices)
}

#[allow(clippy::too_many_arguments)]
fn exec_context(
    request: &pb::AgentRunRequest,
    request_context: &pb::RequestContext,
    conversation_id: &ConversationId,
    model_id: &str,
    subagents_disabled: bool,
    semantic_search_disabled: bool,
    is_subagent: bool,
    overrides: &[(
        crate::model::SubagentKind,
        crate::model::SubagentModelOverride,
    )],
    subagent_choices: &[SubagentChoice],
    workspace_location: WorkspaceLocation,
    mcp_routes: McpRoutes,
    minimal_mode: bool,
) -> ExecContext {
    let subagent_model = overrides.first().map(|(_, value)| match value {
        crate::model::SubagentModelOverride::Explicit(model) => {
            SubagentModel::Model(model.model_id.clone())
        }
        crate::model::SubagentModelOverride::Inherit => SubagentModel::Model(model_id.into()),
        crate::model::SubagentModelOverride::Disabled => SubagentModel::Disabled,
    });
    let env = request_context.env.clone().unwrap_or_default();
    ExecContext {
        conversation_id: conversation_id.to_string(),
        root_conversation_id: request
            .conversation_group_id
            .clone()
            .unwrap_or_else(|| conversation_id.to_string()),
        default_subagent_model: model_id.into(),
        subagent_model,
        allow_subagents: !is_subagent && !subagents_disabled,
        subagents_disabled,
        subagent_choices: subagent_choices.to_vec(),
        semantic_search_disabled,
        terminals_folder: env.terminals_folder,
        os_version: env.os_version,
        project_folder: env.project_folder,
        workspace_paths: env.workspace_paths,
        workspace_location,
        admin_command_denylist: request_context.admin_command_denylist.clone(),
        mcp_routes,
        minimal_mode,
    }
}

/// Paths and OS versions describe the environment, not which machine owns it.
/// A group id is not a workspace binding: a child must have its own composer row.
async fn composer_location(
    request: &pb::AgentRunRequest,
    db: Option<&std::path::Path>,
) -> WorkspaceLocation {
    use sqlx::{sqlite::SqliteConnectOptions, ConnectOptions};

    let (Some(id), Some(db)) = (
        request
            .conversation_id
            .as_deref()
            .filter(|id| !id.is_empty()),
        db,
    ) else {
        return WorkspaceLocation::Unknown;
    };
    let Ok(mut connection) = SqliteConnectOptions::new()
        .filename(db)
        .read_only(true)
        .connect()
        .await
    else {
        return WorkspaceLocation::Unknown;
    };
    let Ok(Some((scheme, authority))) = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT json_extract(value, '$.workspaceIdentifier.uri.scheme'),
                json_extract(value, '$.workspaceIdentifier.uri.authority')
         FROM composerHeaders WHERE composerId = ?",
    )
    .bind(id)
    .fetch_optional(&mut connection)
    .await
    else {
        return WorkspaceLocation::Unknown;
    };
    match (scheme.as_str(), authority.as_deref()) {
        ("file", None | Some("")) => WorkspaceLocation::Local,
        ("vscode-remote", Some(authority)) => authority
            .strip_prefix("ssh-remote+")
            .filter(|host| !host.is_empty() && host.trim() == *host)
            .map_or(WorkspaceLocation::Unknown, |host| {
                WorkspaceLocation::Ssh(host.to_owned())
            }),
        _ => WorkspaceLocation::Unknown,
    }
}

#[cfg(test)]
mod workspace_tests {
    use super::*;
    use sqlx::{sqlite::SqliteConnectOptions, ConnectOptions};

    #[tokio::test]
    async fn only_the_current_composer_uri_identifies_the_workspace_machine() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.vscdb");
        let mut conn = SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::query("CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, value TEXT)")
            .execute(&mut conn)
            .await
            .unwrap();
        let cases = [
            ("local", "file", "", WorkspaceLocation::Local),
            (
                "ssh",
                "vscode-remote",
                "ssh-remote+team_host",
                WorkspaceLocation::Ssh("team_host".into()),
            ),
            (
                "container",
                "vscode-remote",
                "dev-container+team_host",
                WorkspaceLocation::Unknown,
            ),
            (
                "empty",
                "vscode-remote",
                "ssh-remote+",
                WorkspaceLocation::Unknown,
            ),
            ("unc", "file", "other-machine", WorkspaceLocation::Unknown),
        ];
        for (id, scheme, authority, expected) in cases {
            let value = serde_json::json!({"workspaceIdentifier":{"uri":{
                "scheme":scheme, "authority":authority, "path":"/same/project"
            }}});
            sqlx::query("INSERT INTO composerHeaders VALUES (?, ?)")
                .bind(id)
                .bind(value.to_string())
                .execute(&mut conn)
                .await
                .unwrap();
            let request = pb::AgentRunRequest {
                conversation_id: Some(id.into()),
                conversation_group_id: Some("ssh".into()),
                ..Default::default()
            };
            assert_eq!(composer_location(&request, Some(&db)).await, expected);
        }
        for id in [None, Some("missing".into())] {
            let request = pb::AgentRunRequest {
                conversation_id: id,
                conversation_group_id: Some("ssh".into()),
                ..Default::default()
            };
            assert_eq!(
                composer_location(&request, Some(&db)).await,
                WorkspaceLocation::Unknown
            );
        }
    }
}

#[cfg(test)]
mod pruned_history_tests {
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        cursor::{prompting::PromptAssets, transport::TransportRegistry},
        model::ModelInvocation,
        provider::{Provider, ProviderStream},
    };

    struct PendingProvider;

    impl Provider for PendingProvider {
        fn stream(
            &self,
            invocation: ModelInvocation,
            _cancellation: CancellationToken,
        ) -> ProviderStream {
            let _ = invocation.request;
            Box::pin(futures_util::stream::pending())
        }
    }

    fn compiler() -> PromptCompiler {
        let assets = PromptAssets::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("prompt/cursor")
                .as_path(),
        )
        .unwrap();
        PromptCompiler::new(assets)
    }

    async fn temp_store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", directory.path().join("test.db").display());
        let store = Store::connect(&url).await.unwrap();
        (directory, store)
    }

    fn user_request(
        conversation_id: &str,
        conversation_state: Option<pb::ConversationStateStructure>,
    ) -> pb::AgentRunRequest {
        pb::AgentRunRequest {
            action: Some(pb::ConversationAction {
                action: Some(pb::conversation_action::Action::UserMessageAction(
                    pb::UserMessageAction {
                        user_message: Some(pb::UserMessage {
                            text: "hello".into(),
                            message_id: "user-1".into(),
                            mode: pb::AgentMode::Agent as i32,
                            ..Default::default()
                        }),
                        request_context: Some(pb::RequestContext::default()),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            conversation_id: Some(conversation_id.into()),
            requested_model: Some(pb::RequestedModel {
                model_id: "test-model".into(),
                ..Default::default()
            }),
            conversation_state,
            ..Default::default()
        }
    }

    async fn pruned_conversation(store: &Store, id: &str) -> ConversationId {
        let conversation = ConversationId::new(id);
        let stale = store.ensure_conversation(&conversation).await.unwrap();
        sqlx::query("DELETE FROM conversation_checkpoints WHERE checkpoint_id = ?")
            .bind(stale.0)
            .execute(store.pool())
            .await
            .unwrap();
        conversation
    }

    async fn run_prepare(store: &Store, request: &pb::AgentRunRequest) -> Result<PreparedRun> {
        let registry = TransportRegistry::new(store.clone(), Arc::new(PendingProvider), compiler());
        let handle = registry.get_or_create("request").await.unwrap();
        let blob_sync = BlobSynchronizer::new("request".into(), store.clone(), handle.clone());
        let context_sync = RequestContextSynchronizer::new(handle.clone());
        let checkpoint = CheckpointBuilder::new(
            store.clone(),
            blob_sync.clone(),
            None,
            request.conversation_state.clone(),
        );
        let compiler = compiler();
        let result = prepare(
            "request",
            request,
            PrepareDependencies {
                compiler: &compiler,
                store,
                checkpoint: &checkpoint,
                blob_sync: &blob_sync,
                context_sync: &context_sync,
                local_rules_dir: None,
                plugins: None,
                subagent_identity: false,
            },
        )
        .await
        .map(|(prepared, _)| prepared);
        registry.shutdown().await;
        result
    }

    #[tokio::test]
    async fn a_followup_without_state_on_pruned_history_is_rejected() {
        let (_directory, store) = temp_store().await;
        let conversation = pruned_conversation(&store, "pruned-conversation").await;

        let error = run_prepare(&store, &user_request(conversation.as_str(), None))
            .await
            .expect_err("a pruned conversation requires conversation_state for a followup");
        assert!(error.to_string().contains("history was pruned"));
        assert!(store.history_pruned(&conversation).await.unwrap());
    }

    #[tokio::test]
    async fn an_empty_state_on_pruned_history_is_rejected() {
        let (_directory, store) = temp_store().await;
        let conversation = pruned_conversation(&store, "pruned-empty-state").await;

        let error = run_prepare(
            &store,
            &user_request(
                conversation.as_str(),
                Some(pb::ConversationStateStructure::default()),
            ),
        )
        .await
        .expect_err("an empty conversation_state does not restore pruned history");
        assert!(error.to_string().contains("history was pruned"));
    }

    #[tokio::test]
    async fn a_resume_action_without_state_on_pruned_history_is_rejected() {
        let (_directory, store) = temp_store().await;
        let conversation = pruned_conversation(&store, "pruned-resume").await;
        let request = pb::AgentRunRequest {
            action: Some(pb::ConversationAction {
                action: Some(pb::conversation_action::Action::ResumeAction(
                    pb::ResumeAction {
                        request_context: Some(pb::RequestContext::default()),
                    },
                )),
                ..Default::default()
            }),
            conversation_id: Some(conversation.as_str().into()),
            requested_model: Some(pb::RequestedModel {
                model_id: "test-model".into(),
                ..Default::default()
            }),
            ..Default::default()
        };

        let error = run_prepare(&store, &request)
            .await
            .expect_err("non-user actions must also not resume pruned history without state");
        assert!(error.to_string().contains("history was pruned"));
    }

    #[tokio::test]
    async fn a_non_empty_state_restores_pruned_history_and_clears_the_marker() {
        use crate::cursor::checkpoint::messages::stable_messages;

        let (_directory, store) = temp_store().await;
        let conversation = pruned_conversation(&store, "pruned-restored").await;
        let prior = CanonicalMessage::text("u1", Role::User, Origin::User, "prior question");
        let mut root_ids = Vec::new();
        for root in
            stable_messages("test prompt", std::slice::from_ref(&prior), "test-model").unwrap()
        {
            let id = store.put_blob(&root, &[]).await.unwrap();
            root_ids.push(id.as_bytes().to_vec());
        }
        let request = user_request(
            conversation.as_str(),
            Some(pb::ConversationStateStructure {
                root_prompt_messages_json: root_ids,
                mode: Some(pb::AgentMode::Agent as i32),
                ..Default::default()
            }),
        );

        let prepared = run_prepare(&store, &request)
            .await
            .expect("non-empty conversation_state restores pruned history");
        assert!(!store.history_pruned(&conversation).await.unwrap());
        let restored = store
            .load_checkpoint_messages(prepared.base_checkpoint_id)
            .await
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].role, Role::User);
        assert!(matches!(
            &restored[0].content,
            MessageContent::Parts { parts }
                if parts.iter().any(|part| matches!(
                    part,
                    ContentPart::Text { text } if text == "prior question"
                ))
        ));

        let mut followup = user_request(conversation.as_str(), None);
        if let Some(pb::conversation_action::Action::UserMessageAction(action)) = followup
            .action
            .as_mut()
            .and_then(|action| action.action.as_mut())
        {
            action
                .user_message
                .as_mut()
                .expect("user message")
                .message_id = "user-2".into();
        }
        let next = run_prepare(&store, &followup)
            .await
            .expect("a no-state follow-up is allowed once the marker is cleared");
        assert_eq!(next.conversation_id, conversation);
    }

    #[tokio::test]
    async fn a_restored_pruned_history_keeps_inline_read_image_bytes() {
        use crate::cursor::checkpoint::messages::stable_messages;
        use crate::model::{
            CanonicalMessage, ContentPart, MessageContent, Origin, Role, ToolCallContent,
            ToolResultContent, ToolRoundId,
        };

        let (_directory, store) = temp_store().await;
        let conversation = pruned_conversation(&store, "pruned-read-image").await;
        let image = b"read image bytes".to_vec();
        let assistant = CanonicalMessage {
            message_id: "assistant-1".into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            runtime_event_id: None,
            content: MessageContent::Assistant {
                text: String::new(),
                thinking: String::new(),
                tool_round_id: Some(ToolRoundId::new("round-1")),
                replay_state: None,
                tool_calls: vec![ToolCallContent {
                    index: 0,
                    call_id: "call-1".into(),
                    name: "Read".into(),
                    arguments: serde_json::json!({"path": "/tmp/a.png"}),
                }],
            },
        };
        let tool_result = CanonicalMessage {
            message_id: "result-1".into(),
            role: Role::Tool,
            origin: Origin::Tool,
            runtime_event_id: None,
            content: MessageContent::ToolResult(ToolResultContent {
                call_id: "call-1".into(),
                name: "Read".into(),
                content: "Read image file: /tmp/a.png".into(),
                is_error: false,
                provider_parts: vec![
                    ContentPart::Text {
                        text: "Read image file: /tmp/a.png".into(),
                    },
                    ContentPart::Image {
                        mime_type: "image/png".into(),
                        data: image.clone(),
                    },
                ],
            }),
        };
        let mut root_ids = Vec::new();
        for root in stable_messages("test prompt", &[assistant, tool_result], "test-model").unwrap()
        {
            let id = store.put_blob(&root, &[]).await.unwrap();
            root_ids.push(id.as_bytes().to_vec());
        }
        let request = user_request(
            conversation.as_str(),
            Some(pb::ConversationStateStructure {
                root_prompt_messages_json: root_ids,
                mode: Some(pb::AgentMode::Agent as i32),
                ..Default::default()
            }),
        );

        let prepared = run_prepare(&store, &request)
            .await
            .expect("conversation_state restores the pruned read image history");
        assert!(!store.history_pruned(&conversation).await.unwrap());
        let restored = store
            .load_checkpoint_messages(prepared.base_checkpoint_id)
            .await
            .unwrap();
        let result = restored
            .iter()
            .find_map(|message| match &message.content {
                MessageContent::ToolResult(result) => Some(result),
                _ => None,
            })
            .expect("restored tool result");
        assert!(result.provider_parts.iter().any(|part| matches!(
            part,
            ContentPart::Image { mime_type, data }
                if mime_type == "image/png" && data == &image
        )));
    }

    #[tokio::test]
    async fn a_live_history_with_inline_read_image_reuses_its_checkpoint() {
        use crate::cursor::checkpoint::messages::stable_messages;
        use crate::model::{
            CanonicalMessage, ContentPart, MessageContent, Origin, Role, ToolCallContent,
            ToolResultContent, ToolRoundId,
        };

        let (_directory, store) = temp_store().await;
        let conversation = ConversationId::new("live-read-image");
        let history = vec![
            CanonicalMessage::text("u1", Role::User, Origin::User, "look at this"),
            CanonicalMessage {
                message_id: "assistant-1".into(),
                role: Role::Assistant,
                origin: Origin::Assistant,
                runtime_event_id: None,
                content: MessageContent::Assistant {
                    text: String::new(),
                    thinking: String::new(),
                    tool_round_id: Some(ToolRoundId::new("round-1")),
                    replay_state: None,
                    tool_calls: vec![ToolCallContent {
                        index: 0,
                        call_id: "call-1".into(),
                        name: "Read".into(),
                        arguments: serde_json::json!({"path": "/tmp/a.png"}),
                    }],
                },
            },
            CanonicalMessage {
                message_id: "result-1".into(),
                role: Role::Tool,
                origin: Origin::Tool,
                runtime_event_id: None,
                content: MessageContent::ToolResult(ToolResultContent {
                    call_id: "call-1".into(),
                    name: "Read".into(),
                    content: "Read image file: /tmp/a.png".into(),
                    is_error: false,
                    provider_parts: vec![
                        ContentPart::Text {
                            text: "Read image file: /tmp/a.png".into(),
                        },
                        ContentPart::Image {
                            mime_type: "image/png".into(),
                            data: b"read image bytes".to_vec(),
                        },
                    ],
                }),
            },
        ];
        let existing = store
            .import_checkpoint(&conversation, &history)
            .await
            .unwrap();
        sqlx::query("UPDATE conversations SET current_checkpoint_id=? WHERE conversation_id=?")
            .bind(existing.0)
            .bind(conversation.as_str())
            .execute(store.pool())
            .await
            .unwrap();
        let mut root_ids = Vec::new();
        for root in stable_messages("test prompt", &history, "test-model").unwrap() {
            let id = store.put_blob(&root, &[]).await.unwrap();
            root_ids.push(id.as_bytes().to_vec());
        }
        let checkpoints_before: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM conversation_checkpoints WHERE conversation_id = ?",
        )
        .bind(conversation.as_str())
        .fetch_one(store.pool())
        .await
        .unwrap();
        let request = user_request(
            conversation.as_str(),
            Some(pb::ConversationStateStructure {
                root_prompt_messages_json: root_ids,
                mode: Some(pb::AgentMode::Agent as i32),
                ..Default::default()
            }),
        );

        let prepared = run_prepare(&store, &request)
            .await
            .expect("matching inline image history reuses the live checkpoint");
        assert_eq!(prepared.base_checkpoint_id, existing);
        let checkpoints_after: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM conversation_checkpoints WHERE conversation_id = ?",
        )
        .bind(conversation.as_str())
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            checkpoints_after, checkpoints_before,
            "a matching live history must not create another branch"
        );
    }

    #[tokio::test]
    async fn a_fresh_conversation_without_state_starts_at_a_new_root() {
        let (_directory, store) = temp_store().await;
        let conversation = ConversationId::new("fresh-conversation");

        let prepared = run_prepare(&store, &user_request(conversation.as_str(), None))
            .await
            .expect("new conversations do not require conversation_state");
        assert_eq!(prepared.conversation_id, conversation);
        assert!(!store.history_pruned(&conversation).await.unwrap());
    }

    #[tokio::test]
    async fn a_subagent_without_state_is_not_blocked_by_pruned_history() {
        let (_directory, store) = temp_store().await;
        let conversation = pruned_conversation(&store, "pruned-subagent").await;
        let mut request = user_request(conversation.as_str(), None);
        request.subagent_type_name = Some("generalPurpose".into());

        let prepared = run_prepare(&store, &request)
            .await
            .expect("subagent runs have no wire checkpoint");
        assert_eq!(prepared.conversation_id, conversation);
        assert!(store.history_pruned(&conversation).await.unwrap());
    }
}
