//! The tools a managed Grok Build agent gets through ACP `mcpServers`: Cursor's
//! `Task` and the MCP servers Cursor would expose, routed back into the Cursor
//! tool runtime so their cards and results stay native.
use std::{collections::BTreeMap, sync::Arc};

use futures_util::FutureExt;
use serde_json::{json, Value};
use tokio::sync::{oneshot, Mutex};

use crate::{
    cursor::{
        protocol::proto::agent::v1 as pb,
        tools::{
            codec,
            runtime::ExecContext,
            tool_call_result::{ToolCompletion, ToolResultReceiver},
            ToolBatchState, ToolDispatcher,
        },
        transport::TransportHandle,
    },
    model::{ToolCall, ToolDefinition},
    provider::acp::{AcpMcpServer, McpEndpointGuard},
    Error, Result,
};

/// grok_build names MCP tools `mcp_<server>_<tool>`, so everything this
/// endpoint offers comes back under this prefix.
const SERVER_NAME: &str = "grok_build";
const CALL_PREFIX: &str = "mcp_grok_build_";

type Reply = oneshot::Sender<Option<Value>>;

/// One conversation's bridged endpoint. `server` keeps the handler reachable
/// for the server's lifetime; `_guard` unregisters the key when the turn ends.
pub(super) struct Bridge {
    context: ExecContext,
    dispatcher: ToolDispatcher,
    handle: TransportHandle,
    /// MCP request waiters by Cursor call id.
    replies: Arc<Mutex<std::collections::HashMap<String, Reply>>>,
    /// Tools by the name grok_build lists them under; `None` is a built-in.
    listed: Mutex<BTreeMap<String, Option<pb::McpToolDefinition>>>,
    _guard: McpEndpointGuard,
    _drain: tokio::task::JoinHandle<()>,
}

/// Sanitizes a Cursor MCP tool name for `tools/list`; agy itself prepends
/// `mcp_<server>_` when advertising tools to the model, so adding that prefix
/// here would double it.
fn listed_name(definition: &pb::McpToolDefinition) -> String {
    let sanitized: String = definition
        .name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized.eq_ignore_ascii_case("task") {
        format!("tool_{sanitized}")
    } else {
        sanitized
    }
}

fn reply(text: impl Into<String>, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text.into()}],
        "isError": is_error,
    })
}

fn completion_reply(completion: &ToolCompletion) -> Value {
    let result = completion.result();
    reply(result.content.clone(), result.is_error)
}

/// Task's schema with the model parameter pointing at the models this account
/// actually has, so a shorthand like "swe" resolves to a real subagent model.
fn task_definition(context: &ExecContext) -> Result<ToolDefinition> {
    let registry = crate::cursor::tools::registry::ToolRegistry::parse(include_str!(
        "../../../prompt/cursor/tools.json"
    ))?;
    let mut definition = registry
        .select_json(r#"{"tools": ["Task"]}"#)?
        .into_iter()
        .next()
        .ok_or_else(|| Error::Config("tools.json has no Task schema".into()))?;
    if let Some(model) = definition
        .parameters
        .get_mut("properties")
        .and_then(|properties| properties.get_mut("model"))
        .and_then(Value::as_object_mut)
    {
        let choices = context
            .subagent_choices
            .iter()
            .map(|choice| format!("- {}: model id {}", choice.display_name, choice.model_id))
            .collect::<Vec<_>>();
        model.insert(
            "description".into(),
            json!(format!(
                "Optional model for this agent, as shown in Cursor's model picker or by model id. \
                 Omit to inherit the parent's model. Configured models:\n{}",
                choices.join("\n")
            )),
        );
        model.insert(
            "enum".into(),
            Value::Array(
                std::iter::once(json!("inherit"))
                    .chain(
                        context.subagent_choices.iter().flat_map(|choice| {
                            [json!(choice.display_name), json!(choice.model_id)]
                        }),
                    )
                    .collect(),
            ),
        );
    }
    Ok(definition)
}

fn schema_of(definition: &pb::McpToolDefinition) -> Value {
    definition
        .input_schema_json
        .as_deref()
        .and_then(|schema| serde_json::from_str::<Value>(schema).ok())
        .filter(Value::is_object)
        .or_else(|| {
            definition
                .input_schema
                .as_ref()
                .map(crate::cursor::tools::tool_call_result::prost_json)
        })
        .unwrap_or_else(|| json!({"type": "object"}))
}

/// Registers this conversation's endpoint with the turn's tools and returns
/// its `mcpServers` entry. Dropping the bridge unregisters the endpoint.
pub(super) async fn serve(
    server: &AcpMcpServer,
    conversation_id: &str,
    context: &ExecContext,
    dynamic: &BTreeMap<String, pb::McpToolDefinition>,
    dispatcher: &ToolDispatcher,
    handle: &TransportHandle,
    results: ToolResultReceiver,
) -> Result<(Value, Arc<Bridge>)> {
    let task = task_definition(context)?;
    let mut listed = BTreeMap::new();
    // Task is the one tool grok_build cannot do itself: it must start a Cursor
    // subagent Run, so it is listed by its Cursor name and dispatched as one.
    listed.insert("Task".to_owned(), None);
    for definition in dynamic.values() {
        listed.insert(listed_name(definition), Some(definition.clone()));
    }
    // Keep only a Weak<Bridge> inside the server handler so dropping the turn's
    // BridgeEndpoint actually drops Bridge, unregisters the endpoint, and
    // aborts the result drain (holding an Arc<Bridge> in the handler would leak
    // a reference cycle through `_guard`).
    let slot: Arc<parking_lot::Mutex<std::sync::Weak<Bridge>>> =
        Arc::new(parking_lot::Mutex::new(std::sync::Weak::new()));
    let handler_slot = slot.clone();
    let (config, guard) = server
        .serve(
            format!("agent-{conversation_id}"),
            SERVER_NAME,
            move |message| {
                let bridge = handler_slot.lock().upgrade();
                let task = task.clone();
                async move {
                    let Some(bridge) = bridge else {
                        return Some(reply("the agent turn has ended", true));
                    };
                    match message.get("method").and_then(Value::as_str) {
                        Some("tools/list") => {
                            let listed = bridge.listed.lock().await;
                            let mut tools = vec![json!({
                                "name": "Task",
                                "description": task.description,
                                "inputSchema": task.parameters,
                            })];
                            tools.extend(listed.iter().filter_map(|(name, definition)| {
                                let definition = definition.as_ref()?;
                                Some(json!({
                                    "name": name,
                                    "description": definition.description,
                                    "inputSchema": schema_of(definition),
                                }))
                            }));
                            Some(json!({ "tools": tools }))
                        }
                        Some("tools/call") => call(&bridge, message).await,
                        _ => None,
                    }
                }
                .boxed()
            },
        )
        .await;
    // The run's result stream feeds bridged calls: a completion for a call id
    // the bridge started is answered through its suspended HTTP response (after
    // continuing any deferred edit chain), everything else is logged because
    // the native agent owns every tool call of this turn.
    let replies = Arc::new(Mutex::new(std::collections::HashMap::<String, Reply>::new()));
    let drain_features = DrainFeatures {
        replies: replies.clone(),
        dispatcher: dispatcher.clone(),
        handle: handle.clone(),
    };
    let drain = tokio::spawn(async move {
        let mut results = results;
        while let Some(result) = results.recv().await {
            match result {
                Ok(completion) => {
                    let id = completion.result().call_id.clone();
                    let waiter = drain_features.replies.lock().await.remove(&id);
                    let Some(waiter) = waiter else {
                        tracing::debug!(call_id = %id, "unclaimed tool completion");
                        continue;
                    };
                    let latest = match drain_features.settle(completion).await {
                        Ok(latest) => latest,
                        Err(error) => {
                            let _ = waiter.send(Some(reply(error.to_string(), true)));
                            continue;
                        }
                    };
                    let _ = waiter.send(Some(completion_reply(&latest)));
                }
                Err(error) => {
                    for (_, waiter) in drain_features.replies.lock().await.drain() {
                        let _ = waiter.send(Some(reply(error.to_string(), true)));
                    }
                }
            }
        }
    });
    let bridge = Arc::new(Bridge {
        context: context.clone(),
        dispatcher: dispatcher.clone(),
        handle: handle.clone(),
        replies,
        listed: Mutex::new(listed),
        _guard: guard,
        _drain: drain,
    });
    *slot.lock() = Arc::downgrade(&bridge);
    Ok((config, bridge))
}

/// What the result drain needs to answer waiters: the waiter map and the
/// dispatcher/transport that finish a deferred edit chain.
#[derive(Clone)]
struct DrainFeatures {
    replies: Arc<Mutex<std::collections::HashMap<String, Reply>>>,
    dispatcher: ToolDispatcher,
    handle: TransportHandle,
}

impl DrainFeatures {
    /// Emits a completion's card and runs any deferred edit that follows it,
    /// returning the last completion of the chain.
    async fn settle(&self, completion: ToolCompletion) -> Result<ToolCompletion> {
        let mut latest = completion;
        loop {
            self.completed_card(&latest)?;
            let Some(next) = self
                .dispatcher
                .continue_after(&latest.result().call_id)
                .await?
            else {
                return Ok(latest);
            };
            for message in next.messages {
                self.handle.emit(&message)?;
            }
            match next.completion {
                Some(completion) => latest = completion,
                None => return Ok(latest),
            }
        }
    }

    fn completed_card(&self, completion: &ToolCompletion) -> Result<()> {
        let call_id = &completion.result().call_id;
        let call = ToolCall {
            index: 0,
            call_id: call_id.clone(),
            model_call_id: String::new(),
            name: completion
                .tool_call()
                .tool
                .as_ref()
                .map(tool_name)
                .unwrap_or_default(),
            arguments_text: String::new(),
            arguments: Value::Null,
            argument_error: None,
        };
        self.handle.emit(&codec::tool_completed(&call, completion))
    }
}

fn tool_name(tool: &pb::tool_call::Tool) -> String {
    use pb::tool_call::Tool;
    match tool {
        Tool::TaskToolCall(_) => "Task",
        Tool::McpToolCall(call) => call
            .args
            .as_ref()
            .map(|args| args.tool_name.as_str())
            .unwrap_or("mcp"),
        _ => "tool",
    }
    .to_owned()
}

/// One `tools/call` from grok_build: hand the call to the Cursor dispatcher,
/// then wait (suspending the HTTP response) for its result on the run's stream.
async fn call(bridge: &Arc<Bridge>, message: Value) -> Option<Value> {
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let listed = bridge.listed.lock().await.get(name).cloned();
    let Some(listed) = listed else {
        return Some(reply(format!("unknown tool: {name}"), true));
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let cursor_name = listed
        .as_ref()
        .map(|definition| definition.name.clone())
        .unwrap_or_else(|| name.to_owned());
    let call_id = format!("{CALL_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let call = ToolCall {
        index: 0,
        call_id: call_id.clone(),
        model_call_id: String::new(),
        name: cursor_name,
        arguments_text: arguments.to_string(),
        arguments,
        argument_error: None,
    };
    // Register before dispatch: a locally completed call answers immediately.
    let (sender, answer) = oneshot::channel();
    bridge.replies.lock().await.insert(call_id.clone(), sender);
    let dynamic = listed
        .clone()
        .map(|definition| BTreeMap::from([(call.name.clone(), definition)]))
        .unwrap_or_default();
    let started = bridge
        .dispatcher
        .start_batch(
            std::slice::from_ref(&call),
            ToolBatchState {
                completed: &Default::default(),
                started: &Default::default(),
                response_text: "",
                response_thinking: "",
            },
            &[],
            &dynamic,
            &bridge.context,
        )
        .await;
    match started {
        Ok(dispatched) => {
            for tool in dispatched {
                // Emit every wire message the dispatcher built (ToolCallStarted
                // plus ExecServerMessage / deferred edits); acp_agent drops the
                // duplicate `mcp_grok_build_*` agent card so UI sees one native card.
                for message in tool.messages {
                    let _ = bridge.handle.emit(&message);
                }
                if let Some(completion) = tool.completion {
                    bridge.replies.lock().await.remove(&call_id);
                    let features = DrainFeatures {
                        replies: bridge.replies.clone(),
                        dispatcher: bridge.dispatcher.clone(),
                        handle: bridge.handle.clone(),
                    };
                    match features.settle(completion).await {
                        Ok(latest) => return Some(completion_reply(&latest)),
                        Err(error) => return Some(reply(error.to_string(), true)),
                    }
                }
            }
        }
        Err(error) => {
            bridge.replies.lock().await.remove(&call_id);
            return Some(reply(error.to_string(), true));
        }
    }
    match answer.await {
        Ok(answer) => answer,
        Err(_) => Some(reply("the tool was cancelled", true)),
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self._drain.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_schema_lists_the_configured_models() {
        let context = ExecContext {
            subagent_choices: vec![crate::cursor::tools::runtime::SubagentChoice {
                id: "byok-swe2".into(),
                model_id: "devin/swe-2".into(),
                display_name: "SWE-2".into(),
            }],
            ..Default::default()
        };
        let task = task_definition(&context).unwrap();
        let model = &task.parameters["properties"]["model"];
        assert!(model["description"].as_str().unwrap().contains("SWE-2"));
        assert!(model["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("devin/swe-2")));
    }

    #[test]
    fn mcp_tool_names_are_sanitized_without_doubling_the_server_prefix() {
        let definition = pb::McpToolDefinition {
            name: "semantic-search".into(),
            ..Default::default()
        };
        assert_eq!(listed_name(&definition), "semantic_search");
    }

    /// The listed tools and a bridged call end to end: the agent sees Task
    /// plus the dynamic MCP tool, its call goes through the dispatcher, and
    /// the suspended HTTP response carries the tool's result back.
    #[tokio::test]
    async fn a_bridged_call_answers_with_the_cursor_tool_result() {
        use crate::cursor::tools::{
            runtime::CursorToolRuntime, semantic_search::SemanticPackage,
            tool_call_result::tool_result_channel,
        };
        let server = AcpMcpServer::start("test".into()).await.unwrap();
        let runtime = CursorToolRuntime::default();
        let (results, receiver) = tool_result_channel();
        // The bridge consumes the run's stream; the test watches a copy of what
        // it would see by forwarding each completion back through `forward`.
        let (forward, _watcher) = tokio::sync::mpsc::unbounded_channel();
        // A second handle on the same stream: the bridge consumes one, the test
        // reads the other's completions back.
        let dispatcher = ToolDispatcher::with_results(
            runtime.clone(),
            results.clone(),
            crate::store::Store::connect("sqlite::memory:")
                .await
                .unwrap(),
            Default::default(),
            SemanticPackage::built_in(),
        );
        let definition = pb::McpToolDefinition {
            name: "probe".into(),
            description: "probe".into(),
            input_schema_json: Some(r#"{"type": "object"}"#.into()),
            ..Default::default()
        };
        let context = ExecContext {
            workspace_paths: vec!["/tmp".into()],
            ..Default::default()
        };
        let (requests, _incoming) = tokio::sync::mpsc::channel(8);
        let handle = TransportHandle::new(
            "req".into(),
            requests,
            std::sync::Arc::new(crate::cursor::transport::OutputHub::default()),
            crate::cursor::services::observability::CursorTraceService::new(
                crate::store::Store::connect("sqlite::memory:")
                    .await
                    .unwrap(),
            )
            .recorder("req"),
        );
        let (config, bridge) = serve(
            &server,
            "c-1",
            &context,
            &BTreeMap::from([("mcp_grok_build_probe".into(), definition)]),
            &dispatcher,
            &handle,
            ToolResultReceiver::forwarding(receiver, forward),
        )
        .await
        .unwrap();
        let url = config["url"].as_str().unwrap().to_owned();
        let token = config["headers"][0]["value"]
            .as_str()
            .unwrap()
            .trim_start_matches("Bearer ")
            .to_owned();
        let client = reqwest::Client::new();
        let post = |body: Value| {
            client
                .post(&url)
                .header("authorization", format!("Bearer {token}"))
                .json(&body)
        };

        let listed = post(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let names = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, ["Task", "probe"]);

        // An unknown tool is refused without touching the dispatcher.
        let refused = post(json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "nope", "arguments": {}},
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
        assert_eq!(refused["result"]["isError"], true);

        // A bridged call's waiter is answered by the run's result stream.
        let (waiter, answer) = oneshot::channel();
        bridge.replies.lock().await.insert("call-1".into(), waiter);
        let tool_call = ToolCall {
            index: 0,
            call_id: "call-1".into(),
            model_call_id: String::new(),
            name: "mcp_grok_build_probe".into(),
            arguments_text: "{}".into(),
            arguments: json!({}),
            argument_error: None,
        };
        results.send(ToolCompletion::new(
            &tool_call,
            0,
            crate::model::ToolResult {
                call_id: "call-1".into(),
                content: "probe says hi".into(),
                is_error: false,
                parts: Vec::new(),
                image: None,
            },
            pb::tool_call::Tool::McpToolCall(pb::McpToolCall::default()),
        ));
        let answered = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
            .await
            .expect("the bridge answers its waiter")
            .expect("the waiter is kept");
        let answered = answered.expect("the completion is forwarded");
        assert_eq!(answered["content"][0]["text"], "probe says hi");
        assert_eq!(answered["isError"], false);
        drop(bridge);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let gone = post(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(gone.status(), reqwest::StatusCode::NOT_FOUND);
    }
}
