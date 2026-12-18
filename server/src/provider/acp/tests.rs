//! Exercises the `agy acp` channel end to end: wire protocol, reply parsing, pooling, catalog sync and routing.
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{FutureExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::{
    model::{
        ContentPart, ModelInvocation, ModelRequest, ModelSpec, ProjectedContent, ProjectedMessage,
        PromptSpec, ProviderType, Role, ToolCallContent, ToolDefinition, ToolResultContent,
    },
    provider::{FinishReason, ModelEvent, Provider, ProviderRouter},
    store::Store,
    Error,
};

use super::{
    agent::{AcpAgentManager, AgentSessionRequest, AgentSpawn},
    binary,
    connection::{AcpConnection, PermissionPolicy},
    mcp_server::AcpMcpServer,
    pool::AcpPool,
    proxy::{
        matching_user_suffix, render_messages, render_messages_with_handoff, tool_fingerprint,
        ACP_MAX_PROMPT_BYTES,
    },
    AcpModel, Antigravity, Catalog, Connect, Customize, PREFIX, PROVIDER_URL,
};

// -------------------------------------------------------------------------
// A deterministic `agy acp` stand-in driven over duplex pipes.
// -------------------------------------------------------------------------

/// The agent side of a connection: reads client JSON-RPC lines, writes replies.
struct AgentSide {
    read: BufReader<tokio::io::DuplexStream>,
    write: tokio::io::DuplexStream,
    /// Every client message the agent received, in order.
    requests: Arc<Mutex<Vec<Value>>>,
}

/// What the mock agent does when `session/prompt` arrives.
#[derive(Clone)]
enum Prompt {
    /// Streams these text chunks, then resolves `end_turn` with usage.
    Text(&'static [&'static str]),
    /// A thought chunk, a sentence, then a `<byok_tool_call>` block.
    ToolCalls,
    ToolCallsThenEmptySummary,
    UnusableSummary {
        overflow: bool,
    },
    /// Never answers on its own; resolves `cancelled` once `session/cancel`
    /// arrives — the client must send it or the test deadlocks.
    Held,
    /// `session/resume` always errors — the manager must fall back to
    /// `session/new` on a live process.
    RefuseResume,
    /// Emits `usage_update` with full context occupancy while `result.usage`
    /// only carries uncached `inputTokens` (e.g. after `/compact` or caching).
    CachedUsage,
}

fn test_connection() -> (AcpConnection, AgentSide) {
    test_connection_with(PermissionPolicy::DenyAll)
}

fn test_connection_with(permissions: PermissionPolicy) -> (AcpConnection, AgentSide) {
    let (agent_input, conn_stdin) = tokio::io::duplex(8192);
    let (conn_stdout, agent_output) = tokio::io::duplex(8192);
    (
        AcpConnection::for_test(Box::new(conn_stdin), conn_stdout, permissions),
        AgentSide {
            read: BufReader::new(agent_input),
            write: agent_output,
            requests: Arc::new(Mutex::new(Vec::new())),
        },
    )
}

impl AgentSide {
    async fn read_line(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(
            self.read.read_line(&mut line).await.unwrap(),
            0,
            "client closed its stdin"
        );
        let message: Value = serde_json::from_str(line.trim()).unwrap();
        self.requests.lock().unwrap().push(message.clone());
        message
    }

    async fn write_line(&mut self, message: Value) {
        let mut bytes = serde_json::to_vec(&message).unwrap();
        bytes.push(b'\n');
        self.write.write_all(&bytes).await.unwrap();
    }

    /// Reads client messages until a request for `method` shows up.
    async fn read_request(&mut self, method: &str) -> Value {
        loop {
            let message = self.read_line().await;
            if message.get("method").and_then(Value::as_str) == Some(method) {
                return message;
            }
        }
    }

    async fn reply(&mut self, id: Value, result: Value) {
        self.write_line(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await;
    }

    async fn update(&mut self, session: &str, kind: &str, text: &str) {
        self.write_line(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session,
                "update": {"sessionUpdate": kind, "content": {"text": text}},
            },
        }))
        .await;
    }
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": {"promptCapabilities": {"image": true}},
    })
}

/// `configOptions` the way agy reports them: a model picker plus the
/// `thought_level` choices that appear for the selected model.
fn config_options(model: &str) -> Value {
    let levels: &[&str] = if model == "gemini-3-pro" {
        &["low", "high"]
    } else {
        &["none"]
    };
    json!([
        {
            "id": "model",
            "options": [
                {"value": "gemini-3-pro", "name": "Gemini 3 Pro"},
                {"value": "gemini-3-flash", "name": "Gemini 3 Flash"},
            ],
        },
        {
            "id": "thought_level",
            "options": levels.iter().map(|value| json!({"value": value, "name": value})).collect::<Vec<_>>(),
        },
    ])
}

fn session_new_result() -> Value {
    json!({"sessionId": "s-1", "configOptions": config_options("gemini-3-pro")})
}

fn prompt_result(stop_reason: &str) -> Value {
    json!({
        "stopReason": stop_reason,
        "usage": {
            "inputTokens": 12,
            "outputTokens": 5,
            "totalTokens": 17,
            "thoughtTokens": 3,
        },
    })
}

/// Replies to `initialize`, `session/new`, `session/set_config_option` and
/// `session/prompt` forever, so a pooled connection can serve many turns.
async fn run_agent(mut agent: AgentSide, prompt: Prompt) {
    let mut session = String::from("s-1");
    let mut mcp_endpoint: Option<(String, String)> = None;
    loop {
        let message = agent.read_line().await;
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        match message.get("method").and_then(Value::as_str) {
            Some("initialize") => agent.reply(id, initialize_result()).await,
            Some("session/new") => {
                mcp_endpoint = message.pointer("/params/mcpServers/0").and_then(|server| {
                    let url = server.get("url")?.as_str()?.to_owned();
                    let auth = server
                        .pointer("/headers/0/value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    Some((url, auth))
                });
                session = message
                    .pointer("/params/sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("s-1")
                    .to_owned();
                agent.reply(id, session_new_result()).await;
            }
            Some("session/resume") => {
                if matches!(prompt, Prompt::RefuseResume) {
                    agent
                        .write_line(json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": {"code": -32000, "message": "session gone"},
                        }))
                        .await;
                } else {
                    session = "s-resumed".to_owned();
                    agent
                        .reply(id, json!({"sessionId": "s-resumed", "configOptions": config_options("gemini-3-pro")}))
                        .await;
                }
            }
            Some("session/set_config_option") => {
                let model = message
                    .pointer("/params/value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                agent
                    .reply(id, json!({"configOptions": config_options(&model)}))
                    .await;
            }
            Some("session/set_mode") => {
                agent.reply(id, json!({})).await;
            }
            Some("session/prompt") => match &prompt {
                Prompt::Text(chunks) => {
                    for chunk in *chunks {
                        agent.update(&session, "agent_message_chunk", chunk).await;
                    }
                    agent.reply(id, prompt_result("end_turn")).await;
                }
                Prompt::RefuseResume => {
                    agent.update(&session, "agent_message_chunk", "ok").await;
                    agent.reply(id, prompt_result("end_turn")).await;
                }
                Prompt::ToolCalls
                    if message["params"]["prompt"]
                        .to_string()
                        .contains("<conversation_summary>") =>
                {
                    agent
                        .update(&session, "agent_message_chunk", "continued")
                        .await;
                    agent.reply(id, prompt_result("end_turn")).await;
                }
                Prompt::UnusableSummary { overflow: true } if mcp_endpoint.is_some() => {
                    agent
                        .write_line(json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": {"code": -32000, "message": "context_length_exceeded"},
                        }))
                        .await;
                }
                Prompt::UnusableSummary { .. } => {
                    if mcp_endpoint.is_none() {
                        agent
                            .update(&session, "agent_message_chunk", "Let me look that up.")
                            .await;
                    }
                    agent.reply(id, prompt_result("end_turn")).await;
                }
                Prompt::ToolCallsThenEmptySummary if mcp_endpoint.is_none() => {
                    agent.reply(id, prompt_result("end_turn")).await;
                }
                Prompt::ToolCalls | Prompt::ToolCallsThenEmptySummary => {
                    agent
                        .update(&session, "agent_thought_chunk", "picking a tool")
                        .await;
                    agent
                        .update(&session, "agent_message_chunk", "Let me look that up. ")
                        .await;
                    agent
                        .write_line(json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": session,
                                "update": {"sessionUpdate": "usage_update", "used": 4321, "size": 1048576},
                            },
                        }))
                        .await;
                    if let Some((url, auth)) = mcp_endpoint.clone() {
                        // Drive the real loopback MCP endpoint just like `agy acp`:
                        // tools/call suspends until the BYOK client sends back the
                        // ToolResult, then this same session/prompt finishes.
                        let client = reqwest::Client::builder().no_proxy().build().unwrap();
                        let reply = client
                            .post(&url)
                            .header("authorization", &auth)
                            .json(&json!({
                                "jsonrpc": "2.0",
                                "id": 10,
                                "method": "tools/call",
                                "params": {"name": "lookup", "arguments": {"q": "x"}},
                            }))
                            .send()
                            .await
                            .unwrap()
                            .json::<Value>()
                            .await
                            .unwrap();
                        let answer = reply
                            .pointer("/result/content/0/text")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        agent
                            .update(
                                &session,
                                "agent_message_chunk",
                                &format!("Answer: {answer}"),
                            )
                            .await;
                    }
                    agent.reply(id, prompt_result("end_turn")).await;
                }
                Prompt::Held => loop {
                    let incoming = agent.read_line().await;
                    if incoming.get("method").and_then(Value::as_str) == Some("session/cancel") {
                        agent.reply(id, prompt_result("cancelled")).await;
                        break;
                    }
                },
                Prompt::CachedUsage => {
                    agent
                        .write_line(json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": session,
                                "update": {"sessionUpdate": "usage_update", "used": 89_211, "size": 1_048_576},
                            },
                        }))
                        .await;
                    agent
                        .update(&session, "agent_message_chunk", "cached ok")
                        .await;
                    agent
                        .reply(
                            id,
                            json!({
                                "stopReason": "end_turn",
                                "usage": {
                                    "inputTokens": 3_485,
                                    "cachedReadTokens": 85_726,
                                    "outputTokens": 100,
                                    "totalTokens": 89_311,
                                },
                            }),
                        )
                        .await;
                }
            },
            _ => {}
        }
    }
}

struct AgentHandle {
    #[allow(dead_code)]
    join: tokio::task::JoinHandle<()>,
    requests: Arc<Mutex<Vec<Value>>>,
}

struct TestPool {
    pool: Arc<AcpPool>,
    agents: Arc<Mutex<Vec<AgentHandle>>>,
    /// The binary override each spawn got, in spawn order.
    binaries: Arc<Mutex<Vec<Option<PathBuf>>>>,
}

/// A pool whose `agy` processes are in-memory mock agents.
fn test_pool(store: &Store, prompt: Prompt, cwd: PathBuf) -> TestPool {
    let agents = Arc::new(Mutex::new(Vec::new()));
    let binaries = Arc::new(Mutex::new(Vec::new()));
    let pool = AcpPool::with_spawner(
        store.clone(),
        {
            let agents = agents.clone();
            let binaries = binaries.clone();
            Arc::new(move |custom: Option<PathBuf>| {
                let agents = agents.clone();
                let binaries = binaries.clone();
                let prompt = prompt.clone();
                async move {
                    binaries.lock().unwrap().push(custom);
                    let (connection, side) = test_connection();
                    let requests = side.requests.clone();
                    let join = tokio::spawn(run_agent(side, prompt));
                    agents.lock().unwrap().push(AgentHandle { join, requests });
                    Ok(connection)
                }
                .boxed()
            })
        },
        cwd,
    )
    .unwrap();
    TestPool {
        pool: Arc::new(pool),
        agents,
        binaries,
    }
}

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

/// Lease drops release through a spawned task, so give it a moment to land.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

// -------------------------------------------------------------------------
// connection.rs
// -------------------------------------------------------------------------

#[tokio::test]
async fn replies_pair_with_their_requests_by_id() {
    let (connection, mut agent) = test_connection();
    // `request` is lazy: nothing reaches the agent until the future is polled.
    let first = tokio::spawn(connection.request("session/new", json!({})));
    let second = tokio::spawn(connection.request("session/prompt", json!({})));
    let first_id = agent.read_request("session/new").await["id"].clone();
    let second_id = agent.read_request("session/prompt").await["id"].clone();
    // Replies can complete in any order; the id decides who wakes up.
    agent
        .reply(second_id, json!({"stopReason": "end_turn"}))
        .await;
    agent.reply(first_id, json!({"sessionId": "s-1"})).await;
    assert_eq!(second.await.unwrap().unwrap()["stopReason"], "end_turn");
    assert_eq!(first.await.unwrap().unwrap()["sessionId"], "s-1");
}

#[tokio::test]
async fn agent_errors_and_a_dead_agent_fail_their_calls() {
    let (connection, mut agent) = test_connection();
    let failing = tokio::spawn(connection.request("session/prompt", json!({})));
    let id = agent.read_request("session/prompt").await["id"].clone();
    agent
        .write_line(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32000, "message": "model blew up"},
        }))
        .await;
    let error = failing.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("model blew up"), "{error}");

    let pending = tokio::spawn(connection.request("session/new", json!({})));
    let _ = agent.read_request("session/new").await;
    // stdout closing is the only way the client learns the agent is gone.
    drop(agent);
    let error = pending.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("agy"), "{error}");
    assert!(!connection.is_alive());
}

#[tokio::test]
async fn agent_requests_are_cancelled_or_refused() {
    let (_connection, mut agent) = test_connection();
    agent
        .write_line(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "session/request_permission",
            "params": {},
        }))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["id"], 7);
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");

    agent
        .write_line(json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "fs/read_text_file",
            "params": {"path": "/etc/passwd"},
        }))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["id"], 9);
    assert_eq!(answer["error"]["code"], -32601);
}

#[tokio::test]
async fn auto_approve_picks_the_weakest_allow_and_cancels_empty_offers() {
    let (_connection, mut agent) = test_connection_with(PermissionPolicy::AutoApprove);
    let request = |id: i32, options: Value| {
        json!({
            "jsonrpc": "2.0", "id": id,
            "method": "session/request_permission",
            "params": {"options": options},
        })
    };
    // allow_once beats allow_always; neither present means the first option.
    agent
        .write_line(request(
            11,
            json!([
                {"optionId": "always-id", "kind": "allow_always"},
                {"optionId": "once-id", "kind": "allow_once"},
            ]),
        ))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["outcome"], "selected");
    assert_eq!(answer["result"]["outcome"]["optionId"], "once-id");

    agent
        .write_line(request(
            12,
            json!([
                {"optionId": "deny-id", "kind": "reject_once"},
                {"optionId": "always-id", "kind": "allow_always"},
            ]),
        ))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["optionId"], "always-id");

    agent
        .write_line(request(
            13,
            json!([{"optionId": "mystery-id", "kind": "custom"}]),
        ))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["optionId"], "mystery-id");

    agent.write_line(request(14, json!([]))).await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");
}

#[tokio::test]
async fn a_tool_prefix_policy_approves_only_its_own_tools() {
    let (_connection, mut agent) =
        test_connection_with(PermissionPolicy::AllowToolPrefix("mcp_client_".into()));
    let request = |id: i32, name: &str| {
        json!({
            "jsonrpc": "2.0", "id": id,
            "method": "session/request_permission",
            "params": {
                "toolCall": {"name": name},
                "options": [{"optionId": "once-id", "kind": "allow_once"}],
            },
        })
    };
    agent.write_line(request(21, "mcp_client_Task")).await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["optionId"], "once-id");

    agent.write_line(request(22, "run_shell_command")).await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");

    // Real `agy acp` bridges MCP tools via `call_mcp_tool` with `ServerName`
    // in `rawInput` (sometimes JSON-quoted) or `title` like `mcp(client/Shell)`.
    agent
        .write_line(json!({
            "jsonrpc": "2.0", "id": 23,
            "method": "session/request_permission",
            "params": {
                "toolCall": {
                    "name": "call_mcp_tool",
                    "rawInput": {"ServerName": "\"client\"", "ToolName": "\"Shell\""}
                },
                "options": [{"optionId": "once-id", "kind": "allow_once"}],
            },
        }))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["optionId"], "once-id");

    agent
        .write_line(json!({
            "jsonrpc": "2.0", "id": 24,
            "method": "session/request_permission",
            "params": {
                "toolCall": {
                    "title": "mcp(client/Read)",
                    "kind": "other"
                },
                "options": [{"optionId": "once-id", "kind": "allow_once"}],
            },
        }))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["optionId"], "once-id");

    // Other MCP servers and built-in tools mentioning `client/` remain denied.
    agent
        .write_line(json!({
            "jsonrpc": "2.0", "id": 25,
            "method": "session/request_permission",
            "params": {
                "toolCall": {
                    "name": "call_mcp_tool",
                    "rawInput": {"ServerName": "github", "ToolName": "list_issues"}
                },
                "options": [{"optionId": "once-id", "kind": "allow_once"}],
            },
        }))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");

    agent
        .write_line(json!({
            "jsonrpc": "2.0", "id": 26,
            "method": "session/request_permission",
            "params": {
                "toolCall": {
                    "name": "run_shell_command",
                    "kind": "execute",
                    "title": "client/Shell"
                },
                "options": [{"optionId": "once-id", "kind": "allow_once"}],
            },
        }))
        .await;
    let answer = agent.read_line().await;
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");
}

#[cfg(unix)]
#[tokio::test]
async fn a_spawned_agy_process_runs_the_full_handshake() {
    use std::os::unix::fs::PermissionsExt;

    use super::provider::session_new;

    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("agy");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nBYOK_MOCK_AGY=1 exec \"{}\" --exact provider::acp::tests::mock_agent_process\n",
            std::env::current_exe().unwrap().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sandbox = directory.path().join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();

    let connection =
        AcpConnection::spawn(&script, &sandbox, None, "0.1.0", PermissionPolicy::DenyAll).unwrap();
    connection.ensure_initialized().await.unwrap();
    let session = session_new(&connection, "/", "system").await.unwrap();
    assert_eq!(session["sessionId"], "s-1");
    let result = connection
        .request("session/prompt", json!({"sessionId": "s-1", "prompt": []}))
        .await
        .unwrap();
    assert_eq!(result["stopReason"], "end_turn");
    connection.kill().await;
}

/// Runs as `agy acp` inside a spawned copy of this test binary: it speaks the
/// real JSON-RPC stdio protocol, including the permission round trip, before
/// it accepts `session/new`.
#[tokio::test]
async fn mock_agent_process() {
    if std::env::var_os("BYOK_MOCK_AGY").is_none() {
        return;
    }
    use std::io::{BufRead, Write};

    let mut out = std::io::stdout().lock();
    let mut send = move |message: Value| {
        out.write_all(&serde_json::to_vec(&message).unwrap())
            .unwrap();
        out.write_all(b"\n").unwrap();
        out.flush().unwrap();
    };
    let mut permission_answered = (false, false);
    let mut pending_session = None::<Value>;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        match message.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                send(json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": initialize_result(),
                }));
                send(json!({
                    "jsonrpc": "2.0", "id": "perm-1",
                    "method": "session/request_permission", "params": {},
                }));
                send(json!({
                    "jsonrpc": "2.0", "id": "perm-2",
                    "method": "fs/read_text_file", "params": {},
                }));
            }
            Some("session/new") => {
                if permission_answered.0 && permission_answered.1 {
                    send(json!({
                        "jsonrpc": "2.0", "id": message["id"],
                        "result": session_new_result(),
                    }));
                } else {
                    pending_session = Some(message["id"].clone());
                }
            }
            Some("session/set_config_option") => {
                let model = message
                    .pointer("/params/value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                send(json!({
                    "jsonrpc": "2.0", "id": message["id"],
                    "result": {"configOptions": config_options(&model)},
                }));
            }
            Some("session/prompt") => {
                send(json!({
                    "jsonrpc": "2.0", "method": "session/update",
                    "params": {
                        "sessionId": "s-1",
                        "update": {"sessionUpdate": "agent_message_chunk", "content": {"text": "pong"}},
                    },
                }));
                send(json!({
                    "jsonrpc": "2.0", "id": message["id"],
                    "result": prompt_result("end_turn"),
                }));
            }
            Some(_) => {}
            None => {
                let id = message.get("id").cloned().unwrap_or(Value::Null);
                if id == "perm-1"
                    && message.pointer("/result/outcome/outcome") == Some(&json!("cancelled"))
                {
                    permission_answered.0 = true;
                }
                if id == "perm-2" && message.pointer("/error/code") == Some(&json!(-32601)) {
                    permission_answered.1 = true;
                }
                if permission_answered.0 && permission_answered.1 {
                    if let Some(pending) = pending_session.take() {
                        send(json!({
                            "jsonrpc": "2.0", "id": pending,
                            "result": session_new_result(),
                        }));
                    }
                }
            }
        }
    }
}

// -------------------------------------------------------------------------
// proxy.rs — native MCP continuation & prefix reuse
// -------------------------------------------------------------------------

fn text_of(events: &[ModelEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::TextDelta(delta) => Some(delta.as_str()),
            _ => None,
        })
        .collect()
}

fn tool_calls_of(events: &[ModelEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::ToolCallStart { call_id, name, .. } => {
                Some((call_id.clone(), name.clone()))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn matching_user_suffix_ignores_regenerated_message_ids() {
    let committed = vec![
        ProjectedMessage {
            message_id: "old-u1".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text { text: "hi".into() }]),
        },
        ProjectedMessage {
            message_id: "old-a1".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: "hello".into(),
                thinking: "thought".into(),
                replay_state: None,
                calls: Vec::new(),
            },
        },
    ];
    let incoming = vec![
        ProjectedMessage {
            message_id: "new-u1".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text { text: "hi".into() }]),
        },
        ProjectedMessage {
            message_id: "new-a1".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: "hello".into(),
                thinking: String::new(),
                replay_state: None,
                calls: Vec::new(),
            },
        },
        ProjectedMessage {
            message_id: "new-u2".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text {
                text: "follow up".into(),
            }]),
        },
    ];
    assert_eq!(matching_user_suffix(&committed, &incoming), Some(2));
    // Diverged or identical length cannot reuse.
    assert_eq!(matching_user_suffix(&committed, &incoming[..2]), None);
    let mut diverged = incoming.clone();
    diverged[0].content = ProjectedContent::Parts(vec![ContentPart::Text {
        text: "other".into(),
    }]);
    assert_eq!(matching_user_suffix(&committed, &diverged), None);
}

#[test]
fn tool_fingerprint_distinguishes_names_and_schemas() {
    let a = tool_fingerprint(&[ToolDefinition {
        name: "lookup".into(),
        description: "a".into(),
        parameters: json!({"type": "object"}),
    }]);
    let b = tool_fingerprint(&[ToolDefinition {
        name: "lookup".into(),
        description: "b".into(),
        parameters: json!({"type": "object", "required": ["q"]}),
    }]);
    assert_ne!(a, b);
}

#[test]
fn render_messages_keeps_single_user_turn_verbatim_with_images() {
    let blocks = render_messages(&[ProjectedMessage {
        message_id: "m1".into(),
        role: Role::User,
        content: ProjectedContent::Parts(vec![
            ContentPart::Text {
                text: "what is this".into(),
            },
            ContentPart::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            },
        ]),
    }])
    .unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0], json!({"type": "text", "text": "what is this"}));
    assert_eq!(
        blocks[1],
        json!({"type": "image", "mimeType": "image/png", "data": "AQID"})
    );
}

// -------------------------------------------------------------------------
// pool.rs
// -------------------------------------------------------------------------

#[tokio::test]
async fn returned_processes_are_reused() {
    let (directory, store) = test_store().await;
    let test = test_pool(&store, Prompt::Text(&[]), directory.path().join("cwd"));
    let first = test.pool.lease().await.unwrap();
    first.ensure_initialized().await.unwrap();
    drop(first);
    settle().await;
    let second = test.pool.lease().await.unwrap();
    second.ensure_initialized().await.unwrap();
    assert_eq!(test.agents.lock().unwrap().len(), 1, "lease must reuse");
}

#[tokio::test]
async fn leases_wait_for_a_slot_under_the_cap() {
    let (directory, store) = test_store().await;
    let test = test_pool(&store, Prompt::Text(&[]), directory.path().join("cwd"));
    let _first = test.pool.lease().await.unwrap();
    let second = test.pool.lease().await.unwrap();
    assert_eq!(test.agents.lock().unwrap().len(), 2);
    let waiting = tokio::spawn({
        let pool = test.pool.clone();
        async move { pool.lease().await.unwrap() }
    });
    settle().await;
    assert!(!waiting.is_finished(), "cap is two processes");
    second.discard().await;
    waiting.await.unwrap();
    assert_eq!(test.agents.lock().unwrap().len(), 3, "discard respawns");
}

#[tokio::test]
async fn a_binary_change_retires_idle_processes() {
    let (directory, store) = test_store().await;
    let test = test_pool(&store, Prompt::Text(&[]), directory.path().join("cwd"));
    drop(test.pool.lease().await.unwrap());
    settle().await;
    test.pool
        .set_binary_path(Some(PathBuf::from("/bin/true")))
        .await;
    let _lease = test.pool.lease().await.unwrap();
    let binaries = test.binaries.lock().unwrap();
    assert_eq!(binaries.len(), 2);
    assert_eq!(binaries[1], Some(PathBuf::from("/bin/true")));
}

#[tokio::test]
async fn shutdown_refuses_new_leases() {
    let (directory, store) = test_store().await;
    let test = test_pool(&store, Prompt::Text(&[]), directory.path().join("cwd"));
    let _lease = test.pool.lease().await.unwrap();
    test.pool.shutdown().await;
    let error = match test.pool.lease().await {
        Err(error) => error,
        Ok(_) => panic!("a shut-down pool must refuse leases"),
    };
    assert!(error.to_string().contains("shut down"), "{error}");
}

// -------------------------------------------------------------------------
// Catalog + Antigravity channel management
// -------------------------------------------------------------------------

#[test]
fn locate_prefers_the_configured_binary() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("agy");
    std::fs::write(&binary, "#!/bin/sh\n").unwrap();
    assert_eq!(
        binary::locate(Some(binary.to_str().unwrap())).unwrap(),
        binary
    );
    assert!(binary::locate(Some("/definitely/missing/agy")).is_err());
}

#[test]
fn catalog_models_get_acp_hashes_and_effort_capabilities() {
    let catalog = Catalog {
        binary_path: None,
        models: vec![
            AcpModel {
                id: "gemini-3-pro".into(),
                name: Some("Pro".into()),
                efforts: vec!["low".into(), "high".into()],
                context_window: None,
                supports_images: true,
            },
            AcpModel {
                id: "gemini-3-flash".into(),
                name: None,
                efforts: Vec::new(),
                context_window: Some(200_000),
                supports_images: true,
            },
        ],
        disabled: std::collections::HashSet::from(["gemini-3-flash".to_owned()]),
        aliases: std::collections::HashMap::from([("gemini-3-pro".to_owned(), "Work".to_owned())]),
        group_name: None,
        native_agent: true,
    };
    let configs = catalog.configurations().collect::<Vec<_>>();
    assert_eq!(configs.len(), 1, "disabled models stay out");
    let model = &configs[0];
    assert!(model.model_hash.starts_with(PREFIX));
    assert_eq!(model.display_name, "Work");
    assert_eq!(model.group_name.as_deref(), Some("Antigravity"));
    assert_eq!(model.provider_type(), ProviderType::Acp);
    assert_eq!(model.request_url().unwrap(), PROVIDER_URL);
    assert_eq!(model.context_window_tokens, Some(1_000_000));
    let capabilities = model.gateway_capabilities.as_ref().unwrap();
    assert!(capabilities.thinking);
    assert_eq!(capabilities.efforts, ["low", "high"]);
}

#[tokio::test]
async fn connecting_syncs_models_and_their_thought_levels() {
    let (directory, store) = test_store().await;
    let test = test_pool(&store, Prompt::Text(&["hi"]), directory.path().join("cwd"));
    let channel = Antigravity::new(store.clone(), test.pool.clone());
    channel.connect(Connect::default()).await.unwrap();
    let catalog = channel.catalog().await.unwrap().unwrap();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.models[0].id, "gemini-3-pro");
    assert_eq!(catalog.models[0].efforts, ["low", "high"]);
    assert_eq!(catalog.models[1].efforts, ["none"]);

    let configured = store.configured_models().await.unwrap();
    assert_eq!(configured.len(), 2);
    assert!(configured
        .iter()
        .all(|model| model.provider_type() == ProviderType::Acp));
    assert_eq!(configured[0].display_name, "Gemini 3 Pro");

    // A resync keeps selection, aliases and the stored connection details.
    channel.select(vec!["gemini-3-pro".into()]).await.unwrap();
    channel
        .customize(Customize {
            aliases: std::collections::HashMap::from([(
                "gemini-3-pro".to_owned(),
                "Work".to_owned(),
            )]),
            ..Customize::default()
        })
        .await
        .unwrap();
    channel.sync(false, None).await.unwrap();
    let catalog = channel.catalog().await.unwrap().unwrap();
    assert!(catalog.disabled.contains("gemini-3-flash"));
    assert_eq!(catalog.aliases["gemini-3-pro"], "Work");
    let configured = store.configured_models().await.unwrap();
    assert_eq!(configured.len(), 1);
    assert_eq!(configured[0].display_name, "Work");
}

#[tokio::test]
async fn customize_renames_the_group_and_validates_model_ids() {
    let (directory, store) = test_store().await;
    let test = test_pool(&store, Prompt::Text(&[]), directory.path().join("cwd"));
    let channel = Antigravity::new(store.clone(), test.pool.clone());
    channel.connect(Connect::default()).await.unwrap();

    let error = channel
        .customize(Customize {
            aliases: std::collections::HashMap::from([("nope".to_owned(), "x".to_owned())]),
            ..Customize::default()
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no model nope"), "{error}");

    channel
        .customize(Customize {
            group_name: Some("  My ACP  ".into()),
            ..Customize::default()
        })
        .await
        .unwrap();
    let configured = store.configured_models().await.unwrap();
    assert_eq!(configured[0].group_name.as_deref(), Some("My ACP"));

    channel.disconnect().await.unwrap();
    assert!(channel.catalog().await.unwrap().is_none());
    assert!(store
        .configured_models()
        .await
        .unwrap()
        .iter()
        .all(|model| !model.model_hash.starts_with(PREFIX)));
}

// -------------------------------------------------------------------------
// Provider streaming through the router and the public endpoints
// -------------------------------------------------------------------------

fn invocation(
    model_hash: &str,
    tools: Vec<ToolDefinition>,
    effort: Option<&str>,
) -> ModelInvocation {
    let mut model = ModelSpec::new(model_hash);
    model.reasoning.enabled = effort.is_some();
    model.reasoning.effort = effort.map(str::to_owned);
    ModelInvocation {
        call_id: format!("call-{}", uuid::Uuid::new_v4()),
        run_id: format!("run-{}", uuid::Uuid::new_v4()),
        conversation_id: format!("conversation-{}", uuid::Uuid::new_v4()),
        provider_call_index: 0,
        request: ModelRequest {
            prompt: PromptSpec {
                instructions: String::new(),
                tools,
            },
            model,
            history: vec![ProjectedMessage {
                message_id: "m1".into(),
                role: Role::User,
                content: ProjectedContent::Parts(vec![ContentPart::Text { text: "hi".into() }]),
            }],
        },
    }
}

async fn connected_router(
    prompt: Prompt,
) -> (
    tempfile::TempDir,
    Store,
    TestPool,
    ProviderRouter,
    Vec<crate::model::ModelConfig>,
) {
    let (directory, store) = test_store().await;
    let test = test_pool(&store, prompt, directory.path().join("cwd"));
    let channel = Antigravity::new(store.clone(), test.pool.clone());
    channel.connect(Connect::default()).await.unwrap();
    let mcp = AcpMcpServer::start("0.1.0".into()).await.unwrap();
    let plugins = crate::plugin::PluginRegistry::managed(
        store.clone(),
        crate::plugin::PluginRuntime::managed().unwrap(),
        "0.1.0".into(),
    )
    .unwrap();
    let router = ProviderRouter::new(
        store.clone(),
        plugins,
        crate::network::NetworkClients::new(store.clone()),
        test.pool.clone(),
        Some(mcp),
        Duration::from_secs(10),
        Duration::from_secs(10),
    );
    let models = store.configured_models().await.unwrap();
    (directory, store, test, router, models)
}

fn lookup_tool() -> ToolDefinition {
    ToolDefinition {
        name: "lookup".into(),
        description: "Look up a value".into(),
        parameters: json!({"type": "object"}),
    }
}

#[tokio::test]
async fn the_router_streams_thinking_text_mcp_tool_calls_and_resumes_the_same_prompt() {
    let (_dir, _store, test, router, models) = connected_router(Prompt::ToolCalls).await;
    let model = models
        .iter()
        .find(|model| model.model_id == "gemini-3-pro")
        .unwrap();
    let first = invocation(&model.model_hash, vec![lookup_tool()], Some("high"));
    let stream = router.stream(first.clone(), CancellationToken::new());
    futures_util::pin_mut!(stream);
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }

    assert!(matches!(events.first(), Some(ModelEvent::Start { .. })));
    assert!(events
        .iter()
        .any(|event| matches!(event, ModelEvent::ThinkingDelta(delta) if delta.contains("picking a tool"))));
    assert!(events
        .iter()
        .any(|event| matches!(event, ModelEvent::ThinkingEnd)));
    assert_eq!(text_of(&events), "Let me look that up. ");
    let calls = tool_calls_of(&events);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "lookup");
    let tool_call_id = calls[0].0.clone();
    let mid_turn_usage = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("usage_update must surface live context occupancy before ToolUse");
    assert_eq!(mid_turn_usage.context_input_tokens, Some(4321));
    assert_eq!(mid_turn_usage.input_tokens, None);
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Done(FinishReason::ToolUse))
    );

    // Second request carries the tool result: resumes the exact same suspended
    // MCP call and finishes the original `session/prompt` without a new session.
    let mut second = invocation(&model.model_hash, vec![lookup_tool()], Some("high"));
    second.conversation_id = first.conversation_id;
    second.request.history.push(ProjectedMessage {
        message_id: "m2".into(),
        role: Role::Assistant,
        content: ProjectedContent::Assistant {
            text: "Let me look that up. ".into(),
            thinking: String::new(),
            replay_state: None,
            calls: vec![ToolCallContent {
                index: 0,
                call_id: tool_call_id.clone(),
                name: "lookup".into(),
                arguments: json!({"q": "x"}),
            }],
        },
    });
    second.request.history.push(ProjectedMessage {
        message_id: "m3".into(),
        role: Role::Tool,
        content: ProjectedContent::ToolResult(ToolResultContent {
            call_id: tool_call_id,
            name: "lookup".into(),
            content: "42".into(),
            is_error: false,
            image: None,
            provider_parts: Vec::new(),
        }),
    });
    let stream = router.stream(second, CancellationToken::new());
    futures_util::pin_mut!(stream);
    let mut resumed_events = Vec::new();
    while let Some(event) = stream.next().await {
        resumed_events.push(event.unwrap());
    }
    assert_eq!(text_of(&resumed_events), "Answer: 42");
    let usage = resumed_events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("usage event");
    assert_eq!(usage.input_tokens, Some(12));
    // Live `usage_update.used` is authoritative over `result.usage.inputTokens`.
    assert_eq!(usage.context_input_tokens, Some(4321));
    assert_eq!(usage.reasoning_tokens, Some(3));
    assert_eq!(
        resumed_events.last(),
        Some(&ModelEvent::Done(FinishReason::Stop))
    );

    // Only one proxy agent spawned (plus the discovery process = 2 total) and
    // it received exactly one session/prompt + thought_level=high.
    let agents = test.agents.lock().unwrap();
    assert_eq!(agents.len(), 2);
    let requests = agents[1].requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|message| message["method"] == "session/prompt")
            .count(),
        1
    );
    assert!(requests.iter().any(|message| {
        message["method"] == "session/set_config_option"
            && message["params"]["configId"] == "thought_level"
            && message["params"]["value"] == "high"
    }));
    let session_new = requests
        .iter()
        .find(|message| message["method"] == "session/new")
        .expect("proxy session/new");
    let system_append = session_new
        .pointer("/params/_meta/antigravity/systemPrompt/append")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        system_append.contains("<user_info>") && system_append.contains("Workspace Path"),
        "client-tool proxy prompt must guide tool paths to <user_info> Workspace Path: {system_append}"
    );
}

#[tokio::test]
async fn proxy_compaction_replays_committed_results_and_cancels_the_waiting_prompt() {
    use crate::{
        model::{
            CanonicalMessage, ConversationId, Origin, PreparedRun, RunAction, RunId, RunKind,
            ToolResult,
        },
        run::{channel, CommitCause, RunEngine, RunEvent, RunOutcome},
    };

    let (_dir, store, test, router, models) = connected_router(Prompt::ToolCalls).await;
    let model = &models
        .iter()
        .find(|m| m.model_id == "gemini-3-pro")
        .unwrap()
        .model_hash;
    let conversation_id = ConversationId::new("proxy-auto-compact");
    let base_checkpoint_id = store.ensure_conversation(&conversation_id).await.unwrap();
    let run_id = RunId::new("proxy-auto-compact-run");
    let (port, mut session, handle) = channel(run_id.clone(), 64);
    let mut model = ModelSpec::new(model);
    model.context_window_tokens = Some(6_000);
    let prepared = PreparedRun {
        run_id,
        cursor_request_id: None,
        conversation_id,
        kind: RunKind::Root,
        model,
        prompt: PromptSpec {
            instructions: String::new(),
            tools: vec![lookup_tool()],
        },
        initial_messages: vec![CanonicalMessage::text(
            "question",
            Role::User,
            Origin::User,
            "look up a value",
        )],
        action: RunAction::Start,
        base_checkpoint_id,
    };
    let engine = RunEngine::new(store, Arc::new(router));
    let task =
        tokio::spawn(async move { engine.run(prepared, port, CancellationToken::new()).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut committed_result = false;
        let mut started_compaction = false;
        while let Some(event) = session.events.recv().await {
            match event {
                RunEvent::ExecuteToolRound { calls, .. } => {
                    assert!(
                        !started_compaction,
                        "the obsolete MCP prompt must not request tools again"
                    );
                    handle
                        .tool_result(ToolResult {
                            call_id: calls[0].call_id.clone(),
                            content: format!("committed lookup result {}", "value ".repeat(1_500)),
                            is_error: false,
                            parts: Vec::new(),
                            image: None,
                        })
                        .await;
                }
                RunEvent::MessagesCommitted(commit) => {
                    if matches!(commit.cause, CommitCause::ToolResult { .. }) {
                        committed_result = true;
                    }
                    commit.barrier.complete(Ok(()));
                }
                RunEvent::AutoCompactionStarted => {
                    assert!(
                        committed_result,
                        "the tool result must be committed before compaction"
                    );
                    started_compaction = true;
                }
                RunEvent::Ended(outcome) => {
                    assert_eq!(outcome, RunOutcome::Completed);
                    break;
                }
                _ => {}
            }
        }
        assert!(started_compaction);
        assert_eq!(task.await.unwrap(), RunOutcome::Completed);
    })
    .await
    .expect("the tool round and compaction must finish without waiting for TTL");
    let (waiting, replay) = {
        let agents = test.agents.lock().unwrap();
        (agents[1].requests.clone(), agents[2].requests.clone())
    };
    tokio::time::timeout(Duration::from_secs(1), async {
        while !waiting
            .lock()
            .unwrap()
            .iter()
            .any(|m| m["method"] == "session/cancel")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the superseded prompt must be cancelled immediately");
    assert!(replay.lock().unwrap().iter().any(|m| {
        m["method"] == "session/prompt"
            && m["params"]["prompt"]
                .to_string()
                .contains("committed lookup result")
    }));
}

#[tokio::test]
async fn manual_proxy_compaction_retries_without_tools_and_cleans_up_mcp_waiters() {
    for prompt in [
        Prompt::UnusableSummary { overflow: true },
        Prompt::UnusableSummary { overflow: false },
        Prompt::ToolCalls,
        Prompt::ToolCallsThenEmptySummary,
    ] {
        assert_manual_proxy_compaction(prompt).await;
    }
}

async fn assert_manual_proxy_compaction(prompt: Prompt) {
    use crate::{
        model::{CanonicalMessage, ConversationId, Origin, PreparedRun, RunAction, RunId, RunKind},
        run::{channel, CommitCause, RunEngine, RunEvent, RunOutcome},
    };

    let expect_failure = matches!(prompt, Prompt::ToolCallsThenEmptySummary);
    let expect_cancel = matches!(
        prompt,
        Prompt::ToolCalls | Prompt::ToolCallsThenEmptySummary
    );
    let (_dir, store, test, router, models) = connected_router(prompt).await;
    let model = models
        .iter()
        .find(|m| m.model_id == "gemini-3-pro")
        .unwrap();
    let conversation_id = ConversationId::new("proxy-manual-compact");
    let base_checkpoint_id = store
        .import_checkpoint(
            &conversation_id,
            &[CanonicalMessage::text(
                "question",
                Role::User,
                Origin::User,
                "keep this question",
            )],
        )
        .await
        .unwrap();
    let run_id = RunId::new("proxy-manual-compact-run");
    let (port, mut session, _handle) = channel(run_id.clone(), 64);
    let prepared = PreparedRun {
        run_id,
        cursor_request_id: None,
        conversation_id: conversation_id.clone(),
        kind: RunKind::Root,
        model: ModelSpec::new(&model.model_hash),
        prompt: PromptSpec {
            instructions: String::new(),
            tools: vec![lookup_tool()],
        },
        initial_messages: Vec::new(),
        action: RunAction::Compact,
        base_checkpoint_id,
    };
    let engine = RunEngine::new(store.clone(), Arc::new(router));
    let task =
        tokio::spawn(async move { engine.run(prepared, port, CancellationToken::new()).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut summarized = false;
        while let Some(event) = session.events.recv().await {
            match event {
                RunEvent::MessagesCommitted(commit) => {
                    if let CommitCause::Compaction { summary } = commit.cause {
                        assert_eq!(summary, "Let me look that up.");
                        summarized = true;
                    }
                    commit.barrier.complete(Ok(()));
                }
                RunEvent::ExecuteToolRound { .. } => {
                    panic!("compaction must not run returned tools")
                }
                RunEvent::Ended(outcome) => {
                    if expect_failure {
                        assert!(matches!(outcome, RunOutcome::Failed(_)));
                    } else {
                        assert_eq!(outcome, RunOutcome::Completed);
                    }
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(summarized, !expect_failure);
        let outcome = task.await.unwrap();
        assert_eq!(matches!(outcome, RunOutcome::Failed(_)), expect_failure);
        if expect_failure {
            assert_eq!(
                store.load_current_messages(&conversation_id).await.unwrap(),
                store
                    .load_checkpoint_messages(base_checkpoint_id)
                    .await
                    .unwrap(),
            );
        }
        let (waiting, replay) = {
            let agents = test.agents.lock().unwrap();
            assert_eq!(agents.len(), 3);
            (agents[1].requests.clone(), agents[2].requests.clone())
        };
        assert!(replay.lock().unwrap().iter().any(|message| {
            message["method"] == "session/new" && message["params"]["mcpServers"] == json!([])
        }));
        while expect_cancel
            && !waiting
                .lock()
                .unwrap()
                .iter()
                .any(|message| message["method"] == "session/cancel")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("manual compaction must not leave an MCP waiter behind");
}

#[tokio::test]
async fn a_pool_of_suspended_prompts_evicts_its_oldest_waiter() {
    let (_dir, _store, test, router, models) = connected_router(Prompt::ToolCalls).await;
    let model = &models
        .iter()
        .find(|m| m.model_id == "gemini-3-pro")
        .unwrap()
        .model_hash;
    for _ in 0..10 {
        let request = invocation(model, vec![lookup_tool()], None);
        let events: Vec<_> = router
            .stream(request, CancellationToken::new())
            .collect()
            .await;
        assert!(matches!(
            events.last(),
            Some(Ok(ModelEvent::Done(FinishReason::ToolUse)))
        ));
    }
    let connections: Vec<_> = test
        .agents
        .lock()
        .unwrap()
        .iter()
        .skip(1)
        .map(|a| a.requests.clone())
        .collect();
    let was_cancelled = |requests: &Arc<Mutex<Vec<Value>>>| {
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|m| m["method"] == "session/cancel")
    };
    tokio::time::timeout(Duration::from_secs(1), async {
        while !connections[..2].iter().all(was_cancelled) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the two oldest waiters must be evicted");
    assert!(!connections[2..].iter().any(was_cancelled));
}

#[tokio::test]
async fn finish_completed_prefers_live_usage_update_over_uncached_input_tokens() {
    let (_dir, _store, _test, router, models) = connected_router(Prompt::CachedUsage).await;
    let model = models
        .iter()
        .find(|model| model.model_id == "gemini-3-pro")
        .unwrap();
    let stream = router.stream(
        invocation(&model.model_hash, Vec::new(), None),
        CancellationToken::new(),
    );
    futures_util::pin_mut!(stream);
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert_eq!(text_of(&events), "cached ok");
    let final_usage = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Usage(usage) => Some(usage),
            _ => None,
        })
        .next_back()
        .expect("final usage event");
    assert_eq!(final_usage.input_tokens, Some(3_485));
    assert_eq!(final_usage.cache_read_tokens, Some(85_726));
    assert_eq!(final_usage.context_input_tokens, Some(89_211));
}

#[test]
fn render_messages_preserves_latest_user_prompt_and_omits_stale_images() {
    use base64::{engine::general_purpose::STANDARD, Engine};

    let temp = tempfile::tempdir().unwrap();
    let mut messages = vec![
        ProjectedMessage {
            message_id: "request-context:old".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text {
                text: "OLD_RULE".into(),
            }]),
        },
        ProjectedMessage {
            message_id: "runtime:summary:old".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text {
                text: "<conversation_summary>OLD_DECISION</conversation_summary>".into(),
            }]),
        },
        ProjectedMessage {
            message_id: "request-context:new".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text {
                text: "NEW_RULE".into(),
            }]),
        },
        ProjectedMessage {
            message_id: "runtime:summary:auto:new".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text {
                text:
                    "<conversation_summary>\nKeep Durable Context Intact\n</conversation_summary>"
                        .into(),
            }]),
        },
        ProjectedMessage {
            message_id: "ancient-img-1".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![
                ContentPart::Text {
                    text: "ancient screenshot upload".into(),
                },
                ContentPart::Image {
                    mime_type: "image/png".into(),
                    data: b"OLD_IMAGE_PAYLOAD".to_vec(),
                },
            ]),
        },
    ];

    // Exceed ACP_MAX_PROMPT_BYTES even after compacting individual turns so
    // prefix omission + handoff transcript export are both exercised.
    for idx in 0..60 {
        let filler = format!("turn-{idx} {}", "x".repeat(3_500));
        messages.push(ProjectedMessage {
            message_id: format!("u-{idx}"),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text { text: filler }]),
        });
        let call_id = format!("call-{idx}");
        messages.push(ProjectedMessage {
            message_id: format!("a-{idx}"),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: format!("checking step {idx}"),
                thinking: String::new(),
                replay_state: None,
                calls: vec![ToolCallContent {
                    index: 0,
                    call_id: call_id.clone(),
                    name: "Read".into(),
                    arguments: json!({"path": format!("src/file_{idx}.ts")}),
                }],
            },
        });
        messages.push(ProjectedMessage {
            message_id: format!("t-{idx}"),
            role: Role::Tool,
            content: ProjectedContent::ToolResult(ToolResultContent {
                call_id,
                name: "Read".into(),
                content: "tool output ".repeat(500),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
        });
    }

    messages.push(ProjectedMessage {
        message_id: "final-user".into(),
        role: Role::User,
        content: ProjectedContent::Parts(vec![
            ContentPart::Text {
                text: "FINAL_QUERY_MUST_SURVIVE: adjust model-picker.tsx".into(),
            },
            ContentPart::Image {
                mime_type: "image/jpeg".into(),
                data: b"NEW_IMAGE_PAYLOAD".to_vec(),
            },
        ]),
    });

    let blocks =
        render_messages_with_handoff(&messages, Some(temp.path()), Some("conv-trunc-test"))
            .expect("budgeted render should succeed");

    let text_bytes: usize = blocks
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .map(str::len)
        .sum();
    assert!(
        text_bytes <= ACP_MAX_PROMPT_BYTES,
        "text_bytes={text_bytes} exceeded ACP_MAX_PROMPT_BYTES={ACP_MAX_PROMPT_BYTES}"
    );

    let combined_text: String = blocks
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined_text.contains("FINAL_QUERY_MUST_SURVIVE: adjust model-picker.tsx"),
        "trailing user query was lost: {combined_text}"
    );
    assert_eq!(combined_text.matches("NEW_RULE").count(), 1);
    assert_eq!(
        combined_text.matches("Keep Durable Context Intact").count(),
        1
    );
    assert!(!combined_text.contains("OLD_RULE") && !combined_text.contains("OLD_DECISION"));
    assert!(combined_text.contains("earlier image omitted"));

    let transcript_files: Vec<_> = std::fs::read_dir(temp.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md"))
        .collect();
    assert_eq!(transcript_files.len(), 1);
    let transcript_path = transcript_files[0].path();
    assert!(!combined_text.contains(&temp.path().display().to_string()));
    let transcript_body = std::fs::read_to_string(&transcript_path).unwrap();
    assert!(transcript_body.contains("ancient screenshot upload"));
    assert!(transcript_body.contains("FINAL_QUERY_MUST_SURVIVE: adjust model-picker.tsx"));

    let image_blocks: Vec<_> = blocks.iter().filter(|b| b["type"] == "image").collect();
    assert_eq!(image_blocks.len(), 1);
    assert_eq!(
        image_blocks[0]["data"],
        STANDARD.encode(b"NEW_IMAGE_PAYLOAD")
    );
}

#[tokio::test]
async fn a_cancelled_prompt_sends_session_cancel_and_evicts_the_session() {
    let (_dir, _store, test, router, models) = connected_router(Prompt::Held).await;
    let model = models
        .iter()
        .find(|model| model.model_id == "gemini-3-pro")
        .unwrap();
    let cancellation = CancellationToken::new();
    let stream = router.stream(
        invocation(&model.model_hash, Vec::new(), None),
        cancellation.clone(),
    );
    futures_util::pin_mut!(stream);
    assert!(matches!(
        stream.next().await.unwrap().unwrap(),
        ModelEvent::Start { .. }
    ));
    cancellation.cancel();
    assert!(stream.next().await.is_none());
    settle().await;
    let agents = test.agents.lock().unwrap();
    assert_eq!(agents.len(), 2);
    let requests = agents[1].requests.lock().unwrap();
    assert!(requests
        .iter()
        .any(|message| message["method"] == "session/cancel"));
}

#[tokio::test]
async fn multi_turn_stateless_requests_reuse_the_same_acp_session_by_prefix() {
    let (_dir, _store, test, router, models) = connected_router(Prompt::Text(&["hello"])).await;
    let model = models
        .iter()
        .find(|model| model.model_id == "gemini-3-pro")
        .unwrap();

    // Turn 1
    let turn1 = invocation(&model.model_hash, Vec::new(), None);
    let stream = router.stream(turn1, CancellationToken::new());
    futures_util::pin_mut!(stream);
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert_eq!(text_of(&events), "hello");

    // Turn 2 arrives with a brand new conversation_id and fresh message_ids,
    // just like `/byok/v1/chat/completions`.
    let mut turn2 = invocation(&model.model_hash, Vec::new(), None);
    turn2.request.history = vec![
        ProjectedMessage {
            message_id: "fresh-1".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text { text: "hi".into() }]),
        },
        ProjectedMessage {
            message_id: "fresh-2".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: "hello".into(),
                thinking: String::new(),
                replay_state: None,
                calls: Vec::new(),
            },
        },
        ProjectedMessage {
            message_id: "fresh-3".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text {
                text: "second turn".into(),
            }]),
        },
    ];
    let stream = router.stream(turn2, CancellationToken::new());
    futures_util::pin_mut!(stream);
    while let Some(event) = stream.next().await {
        event.unwrap();
    }

    // Reused the same proxy agent (1 discovery + 1 proxy = 2 total) and only
    // sent the incremental user message on the second prompt.
    let agents = test.agents.lock().unwrap();
    assert_eq!(agents.len(), 2);
    let prompts: Vec<Value> = agents[1]
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|message| message["method"] == "session/prompt")
        .cloned()
        .collect();
    assert_eq!(prompts.len(), 2);
    assert_eq!(
        prompts[1]["params"]["prompt"],
        json!([{"type": "text", "text": "second turn"}])
    );
}

#[tokio::test]
async fn byok_endpoints_serve_acp_models_with_native_mcp_tool_roundtrip() {
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let (_dir, store, _test, router, _models) = connected_router(Prompt::ToolCalls).await;
    store
        .set_external_api_settings(crate::store::ExternalApiSettings {
            enabled: true,
            api_key: "secret".into(),
        })
        .await
        .unwrap();
    let plugins = crate::plugin::PluginRegistry::managed(
        store.clone(),
        crate::plugin::PluginRuntime::managed().unwrap(),
        "0.1.0".into(),
    )
    .unwrap();
    let app = crate::api::byok::router(store.clone(), plugins, Arc::new(router), None);

    async fn send(
        app: axum::Router,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer secret");
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let response = app
            .oneshot(
                request
                    .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    let (status, body) = send(app.clone(), "GET", "/byok/v1/models", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("Antigravity/gemini-3-pro"),
        "acp models must be listed: {body}"
    );

    let tools = json!([{
        "type": "function",
        "function": {
            "name": "lookup",
            "description": "Look up a value",
            "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}
        }
    }]);

    // Round 1 (non-streaming): returns native tool_call suspended on MCP.
    let (status, body) = send(
        app.clone(),
        "POST",
        "/byok/v1/chat/completions",
        Some(json!({
            "model": "Antigravity/gemini-3-pro",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": tools,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    let call_id = parsed
        .pointer("/choices/0/message/tool_calls/0/id")
        .and_then(Value::as_str)
        .expect("expected tool_call id")
        .to_owned();
    assert_eq!(
        parsed.pointer("/choices/0/message/tool_calls/0/function/name"),
        Some(&json!("lookup"))
    );

    // Round 2 (streaming SSE): returns the tool result, resumes the suspended
    // MCP call, and finishes the same prompt with the final answer.
    let (status, body) = send(
        app,
        "POST",
        "/byok/v1/chat/completions",
        Some(json!({
            "model": "Antigravity/gemini-3-pro",
            "stream": true,
            "tools": tools,
            "messages": [
                {"role": "user", "content": "hi"},
                {
                    "role": "assistant",
                    "content": "Let me look that up. ",
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": "42"
                }
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("data:"), "expected an SSE stream: {body}");
    assert!(
        body.contains("Answer: 42"),
        "expected resumed answer from same prompt: {body}"
    );
}

#[tokio::test]
async fn a_prompt_records_the_call_and_its_usage() {
    let (_dir, store, _test, router, models) = connected_router(Prompt::Text(&["pong"])).await;
    let model = models
        .iter()
        .find(|model| model.model_id == "gemini-3-flash")
        .unwrap();
    let invocation = invocation(&model.model_hash, Vec::new(), None);
    let call_id = invocation.call_id.clone();
    let stream = router.stream(invocation, CancellationToken::new());
    futures_util::pin_mut!(stream);
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    let call = store.llm_call(&call_id).await.unwrap().unwrap();
    assert_eq!(call.status, "completed");
    assert_eq!(call.provider_url, PROVIDER_URL);
    assert_eq!(call.input_tokens, Some(12));
    assert_eq!(call.output_tokens, Some(5));
}

#[allow(dead_code)]
fn assert_cancelled(error: &Error) {
    assert!(matches!(error, Error::Cancelled), "{error}");
}

// -------------------------------------------------------------------------
// agent.rs — the managed per-conversation `agy acp` sessions
// -------------------------------------------------------------------------

/// Every spawn's request log, in spawn order.
type SpawnLog = Arc<Mutex<Vec<Arc<Mutex<Vec<Value>>>>>>;

/// A manager whose agent processes are the same in-memory mock agents the
/// pool tests use; `spawned` records each new connection's request log.
fn test_agent_manager(
    store: &Store,
    prompt: Prompt,
    dir: &std::path::Path,
) -> (AcpAgentManager, SpawnLog) {
    let spawned: SpawnLog = Arc::new(Mutex::new(Vec::new()));
    let gemini_dir = dir.join("gemini");
    std::fs::create_dir_all(&gemini_dir).unwrap();
    let manager = AcpAgentManager::with_spawner(store.clone(), gemini_dir, {
        let spawned = spawned.clone();
        Arc::new(move |_spawn: AgentSpawn| {
            let spawned = spawned.clone();
            let prompt = prompt.clone();
            async move {
                let (connection, side) = test_connection();
                let requests = side.requests.clone();
                tokio::spawn(run_agent(side, prompt));
                spawned.lock().unwrap().push(requests);
                Ok(connection)
            }
            .boxed()
        })
    });
    (manager, spawned)
}

fn agent_request(conversation: &str, dir: &std::path::Path) -> AgentSessionRequest {
    AgentSessionRequest {
        conversation_id: conversation.into(),
        cwd: dir.join("ws"),
        additional_dirs: Vec::new(),
        model_id: "gemini-3-pro".into(),
        effort: None,
        mode: "auto",
        binary_request: None,
        mcp_servers: Vec::new(),
    }
}

#[tokio::test]
async fn a_new_session_opens_without_system_prompt_append() {
    let (dir, store) = test_store().await;
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let (manager, spawned) = test_agent_manager(&store, Prompt::Text(&[]), dir.path());
    let session = manager
        .lease(agent_request("c1", dir.path()))
        .await
        .unwrap();
    assert_eq!(session.session_id(), "s-1");
    let requests = spawned.lock().unwrap()[0].lock().unwrap().clone();
    let session_new = requests
        .iter()
        .find(|message| message["method"] == "session/new")
        .expect("session/new sent");
    // The managed agent keeps its own system prompt: the engine's tool-banning
    // append must never reach native sessions.
    assert!(
        session_new
            .pointer("/params/_meta/antigravity/systemPrompt/append")
            .is_none(),
        "native session/new must not carry systemPrompt.append: {session_new}"
    );
    assert_eq!(session_new["params"]["cwd"], ws.to_string_lossy().as_ref());
    // Model selection follows; mode lands via session/set_mode.
    assert!(requests.iter().any(|message| {
        message["method"] == "session/set_config_option"
            && message["params"]["configId"] == "model"
            && message["params"]["value"] == "gemini-3-pro"
    }));
    assert!(requests.iter().any(|message| {
        message["method"] == "session/set_mode" && message["params"]["modeId"] == "auto"
    }));
    manager.shutdown().await;
}

#[tokio::test]
async fn an_idle_bound_session_is_reused_for_the_next_turn() {
    let (dir, store) = test_store().await;
    std::fs::create_dir_all(dir.path().join("ws")).unwrap();
    let (manager, spawned) = test_agent_manager(&store, Prompt::Text(&[]), dir.path());
    {
        let _session = manager
            .lease(agent_request("c1", dir.path()))
            .await
            .unwrap();
    }
    let second = manager
        .lease(agent_request("c1", dir.path()))
        .await
        .unwrap();
    assert_eq!(second.session_id(), "s-1");
    assert_eq!(
        spawned.lock().unwrap().len(),
        1,
        "the same process and agy session serve the second turn"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn a_stored_binding_resumes_and_a_refused_resume_starts_fresh() {
    let (dir, store) = test_store().await;
    std::fs::create_dir_all(dir.path().join("ws")).unwrap();
    let (manager, _spawned) = test_agent_manager(&store, Prompt::Text(&[]), dir.path());
    {
        let _session = manager
            .lease(agent_request("c1", dir.path()))
            .await
            .unwrap();
    }
    manager.shutdown().await;

    // A new manager sees the persisted binding: the first process gets a
    // session/resume with the stored agy session id.
    let (manager2, spawned2) = test_agent_manager(&store, Prompt::Text(&[]), dir.path());
    let session = manager2
        .lease(agent_request("c1", dir.path()))
        .await
        .unwrap();
    assert_eq!(session.session_id(), "s-resumed");
    let requests = spawned2.lock().unwrap()[0].lock().unwrap().clone();
    assert!(requests.iter().any(|message| {
        message["method"] == "session/resume" && message["params"]["sessionId"] == "s-1"
    }));
    drop(session);
    manager2.shutdown().await;

    // The agent that refuses resume gets a plain session/new instead.
    let (manager3, spawned3) = test_agent_manager(&store, Prompt::RefuseResume, dir.path());
    // Bind c1's store record again so resume is attempted.
    let session = manager3
        .lease(agent_request("c1", dir.path()))
        .await
        .unwrap();
    assert_eq!(session.session_id(), "s-1");
    let requests = spawned3.lock().unwrap()[0].lock().unwrap().clone();
    assert!(requests.iter().any(|message| {
        message["method"] == "session/resume" && message["params"]["sessionId"] == "s-resumed"
    }));
    assert!(requests
        .iter()
        .any(|message| message["method"] == "session/new"));
    manager3.shutdown().await;
}

#[tokio::test]
async fn cancel_sends_session_cancel_and_evicts_the_process() {
    let (dir, store) = test_store().await;
    std::fs::create_dir_all(dir.path().join("ws")).unwrap();
    let (manager, spawned) = test_agent_manager(&store, Prompt::Text(&[]), dir.path());
    {
        let _session = manager
            .lease(agent_request("c1", dir.path()))
            .await
            .unwrap();
    }
    manager.cancel("c1").await;
    settle().await;
    let requests = spawned.lock().unwrap()[0].lock().unwrap().clone();
    assert!(
        requests.iter().any(|message| {
            message["method"] == "session/cancel" && message["params"]["sessionId"] == "s-1"
        }),
        "agent requests: {}",
        serde_json::to_string_pretty(&requests).unwrap()
    );
    // The next turn cannot reuse the cancelled process: a fresh spawn and a
    // fresh (resumed-or-new) session bind instead.
    let session = manager
        .lease(agent_request("c1", dir.path()))
        .await
        .unwrap();
    assert_eq!(session.session_id(), "s-resumed");
    assert_eq!(spawned.lock().unwrap().len(), 2);
    manager.shutdown().await;
}

#[tokio::test]
async fn reusing_an_agent_session_applies_updated_model_effort_and_mode() {
    let (dir, store) = test_store().await;
    std::fs::create_dir_all(dir.path().join("ws")).unwrap();
    let (manager, spawned) = test_agent_manager(&store, Prompt::Text(&[]), dir.path());
    {
        let _first = manager
            .lease(agent_request("c1", dir.path()))
            .await
            .unwrap();
    }
    {
        let mut second_req = agent_request("c1", dir.path());
        second_req.model_id = "gemini-3-flash".into();
        second_req.effort = Some("low".into());
        second_req.mode = "plan";
        let second = manager.lease(second_req).await.unwrap();
        assert_eq!(second.session_id(), "s-1");
    }
    assert_eq!(spawned.lock().unwrap().len(), 1);
    let requests = spawned.lock().unwrap()[0].lock().unwrap().clone();
    assert!(requests.iter().any(|message| {
        message["method"] == "session/set_config_option"
            && message["params"]["configId"] == "model"
            && message["params"]["value"] == "gemini-3-flash"
    }));
    assert!(requests.iter().any(|message| {
        message["method"] == "session/set_mode" && message["params"]["modeId"] == "plan"
    }));
    manager.shutdown().await;
}

#[test]
fn oversized_user_turn_exports_unabridged_text_and_keeps_its_image() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!("HEAD{}MIDDLE{}TAIL", "界".repeat(40000), "界".repeat(40000));
    let messages = [ProjectedMessage {
        message_id: "input".into(),
        role: Role::User,
        content: ProjectedContent::Parts(vec![
            ContentPart::Text { text: body.clone() },
            ContentPart::Image {
                mime_type: "image/png".into(),
                data: vec![7],
            },
        ]),
    }];
    for export in [None, Some(dir.path())] {
        let blocks = render_messages_with_handoff(&messages, export, None).unwrap();
        let text: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
        assert!(
            text.len() <= ACP_MAX_PROMPT_BYTES
                && text.contains("HEAD")
                && text.contains("TAIL")
                && text.contains("truncated")
                && !text.contains("MIDDLE")
        );
        assert!(blocks.iter().any(|b| b["type"] == "image"));
        if export.is_some() {
            let paths: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            let path = paths
                .iter()
                .find(|p| p.extension().unwrap() == "md")
                .expect("full transcript");
            assert!(!text.contains(dir.path().to_str().unwrap()));
            let transcript = std::fs::read_to_string(path).unwrap();
            assert!(transcript.contains(&body));
            assert!(transcript.contains("data:image/png;base64,Bw=="));
        }
    }
}

#[test]
fn replay_with_older_images_only_archives_over_budget_history() {
    let dir = tempfile::tempdir().unwrap();
    for size in [1, ACP_MAX_PROMPT_BYTES, ACP_MAX_PROMPT_BYTES + 1] {
        let messages = [
            ProjectedMessage {
                message_id: "old".into(),
                role: Role::User,
                content: ProjectedContent::Parts(vec![
                    ContentPart::Text {
                        text: "x".repeat(size),
                    },
                    ContentPart::Image {
                        mime_type: "image/png".into(),
                        data: vec![1; 3],
                    },
                ]),
            },
            ProjectedMessage {
                message_id: "current".into(),
                role: Role::User,
                content: ProjectedContent::Parts(vec![ContentPart::Text {
                    text: "now?".into(),
                }]),
            },
        ];
        let blocks = render_messages_with_handoff(&messages, Some(dir.path()), None).unwrap();
        let prompt: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
        assert!(prompt.contains("now?"));
        assert!(!prompt.contains(dir.path().to_str().unwrap()));
        let paths: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        if size == 1 {
            assert!(
                paths.is_empty(),
                "omitting an old image alone must not write an archive"
            );
        } else {
            assert_eq!(paths.len(), 1, "older archives should not accumulate");
            let archive = std::fs::read_to_string(&paths[0]).unwrap();
            assert!(archive.contains("data:image/png;base64,AQEB"));
        }
    }
}

#[test]
fn inaccessible_archive_does_not_block_bounded_replay() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let messages = [ProjectedMessage {
        message_id: "current".into(),
        role: Role::User,
        content: ProjectedContent::Parts(vec![ContentPart::Text {
            text: format!("{}latest question", "x".repeat(ACP_MAX_PROMPT_BYTES)),
        }]),
    }];
    let blocks = render_messages_with_handoff(&messages, Some(file.path()), None).unwrap();
    let prompt: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
    assert!(prompt.contains("latest question") && prompt.contains("truncated"));
    assert!(prompt.len() <= ACP_MAX_PROMPT_BYTES);
}

#[test]
fn replay_never_keeps_only_part_of_a_parallel_tool_round() {
    let calls = ["alpha", "beta"]
        .into_iter()
        .enumerate()
        .map(|(index, id)| ToolCallContent {
            index,
            call_id: id.into(),
            name: id.into(),
            arguments: json!({"padding": "x".repeat(2000)}),
        });
    let mut messages = vec![ProjectedMessage {
        message_id: "assistant".into(),
        role: Role::Assistant,
        content: ProjectedContent::Assistant {
            text: String::new(),
            calls: calls.collect(),
            thinking: String::new(),
            replay_state: None,
        },
    }];
    for id in ["alpha", "beta"] {
        messages.push(ProjectedMessage {
            message_id: id.into(),
            role: Role::Tool,
            content: ProjectedContent::ToolResult(ToolResultContent {
                call_id: id.into(),
                name: id.into(),
                content: "result".into(),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
        });
    }
    messages.push(ProjectedMessage {
        message_id: "current".into(),
        role: Role::User,
        content: ProjectedContent::Parts(vec![ContentPart::Text {
            text: format!("{}latest question", "z".repeat(ACP_MAX_PROMPT_BYTES)),
        }]),
    });
    let blocks = render_messages(&messages).unwrap();
    let prompt: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
    assert!(prompt.contains("latest question") && prompt.len() <= ACP_MAX_PROMPT_BYTES);
    let kept = [
        "Tool call alpha",
        "Tool call beta",
        "Tool result alpha",
        "Tool result beta",
    ]
    .map(|marker| prompt.contains(marker));
    assert!(kept.iter().all(|present| *present == kept[0]), "{kept:?}");
}

#[test]
fn oversized_multipart_user_turn_preserves_both_ends_across_image() {
    let msg = ProjectedMessage {
        message_id: "user".into(),
        role: Role::User,
        content: ProjectedContent::Parts(vec![
            ContentPart::Text {
                text: format!("FIRST{}", "x".repeat(ACP_MAX_PROMPT_BYTES)),
            },
            ContentPart::Image {
                mime_type: "image/png".into(),
                data: vec![1],
            },
            ContentPart::Text {
                text: format!("{}LAST", "y".repeat(ACP_MAX_PROMPT_BYTES)),
            },
        ]),
    };
    let blocks = render_messages(&[msg]).unwrap();
    let text: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
    assert!(text.contains("FIRST") && text.contains("LAST") && text.len() <= ACP_MAX_PROMPT_BYTES);
}

#[test]
fn replay_caps_image_count_and_encoded_bytes_without_losing_text() {
    let mut parts = vec![ContentPart::Image {
        mime_type: "image/png".into(),
        data: vec![0; 9 * 1024 * 1024],
    }];
    parts.extend((0..64).map(|_| ContentPart::Image {
        mime_type: "image/png".into(),
        data: vec![1],
    }));
    parts.push(ContentPart::Text {
        text: "latest question".into(),
    });
    let blocks = render_messages(&[ProjectedMessage {
        message_id: "latest".into(),
        role: Role::User,
        content: ProjectedContent::Parts(parts),
    }])
    .unwrap();
    let images: Vec<_> = blocks.iter().filter_map(|b| b["data"].as_str()).collect();
    assert!(!images.is_empty() && images.len() <= 8);
    assert!(images.iter().map(|data| data.len()).sum::<usize>() <= 8 * 1024 * 1024);
    let prompt: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
    assert!(prompt.contains("latest question") && prompt.contains("image omitted"));
}
