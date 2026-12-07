//! Adapts the `Provider` trait onto stateful native `agy acp` proxy sessions.
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use crate::{
    model::{ModelInvocation, Usage},
    provider::{CallRecorder, Provider, ProviderStream},
    Result,
};

use super::{connection::AcpConnection, pool::AcpPool};

/// Bridges BYOK `/byok/v1/*` (OpenAI / Anthropic) and non-native Cursor turns
/// onto live `agy acp` sessions with native MCP tool calling and prefix reuse.
pub(crate) struct AcpProvider {
    pool: Arc<AcpPool>,
    mcp: Option<super::AcpMcpServer>,
    recorder: Option<CallRecorder>,
}

impl AcpProvider {
    pub(crate) fn new(pool: Arc<AcpPool>, mcp: Option<super::AcpMcpServer>) -> Self {
        Self {
            pool,
            mcp,
            recorder: None,
        }
    }

    pub(crate) fn with_recorder(mut self, recorder: Option<CallRecorder>) -> Self {
        self.recorder = recorder;
        self
    }
}

impl Provider for AcpProvider {
    fn stream(
        &self,
        invocation: ModelInvocation,
        cancellation: CancellationToken,
    ) -> ProviderStream {
        let pool = self.pool.clone();
        let mcp = self.mcp.clone();
        let recorder = self.recorder.clone();
        let (tx, rx) = mpsc::channel(128);
        tokio::spawn(super::proxy::run_invocation(
            pool,
            mcp,
            recorder,
            invocation,
            cancellation,
            tx,
        ));
        Box::pin(ReceiverStream::new(rx))
    }
}

/// `session/new` used for catalog discovery on the sandbox directory.
pub(crate) async fn session_new(
    connection: &AcpConnection,
    cwd: &str,
    system_append: &str,
) -> Result<Value> {
    let mut params = json!({
        "cwd": cwd,
        "mcpServers": [],
    });
    if !system_append.trim().is_empty() {
        params["_meta"] = json!({
            "antigravity": {
                "systemPrompt": {"append": system_append},
            },
        });
    }
    connection.request("session/new", params).await
}

/// `session/set_config_option`, returning the fresh `configOptions` array when
/// the agent reports one (its `options` lists are how thought levels are read).
pub(crate) async fn set_option(
    connection: &AcpConnection,
    session_id: &str,
    config: &str,
    value: &str,
) -> Result<Option<Value>> {
    let result = connection
        .request(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": config, "value": value}),
        )
        .await?;
    Ok(result.get("configOptions").cloned())
}

/// Whether `configOptions` lists `value` under the option `id`.
pub(crate) fn options_support(options: Option<&Value>, id: &str, value: &str) -> bool {
    options
        .and_then(|options| find_option(options, id))
        .and_then(|option| option.get("options"))
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.get("value").and_then(Value::as_str) == Some(value))
        })
}

/// The `configOptions` entry with `id`: `{"id": "model", "options": [{"value","name"}]}`.
pub(crate) fn find_option<'a>(options: &'a Value, id: &str) -> Option<&'a Value> {
    options
        .as_array()?
        .iter()
        .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
}

pub(crate) fn acp_usage(usage: &Value) -> Usage {
    let input_tokens = usage.get("inputTokens").and_then(Value::as_u64);
    Usage {
        input_tokens,
        context_input_tokens: input_tokens,
        output_tokens: usage.get("outputTokens").and_then(Value::as_u64),
        total_tokens: usage.get("totalTokens").and_then(Value::as_u64),
        cache_read_tokens: usage.get("cachedReadTokens").and_then(Value::as_u64),
        cache_write_tokens: usage.get("cachedWriteTokens").and_then(Value::as_u64),
        reasoning_tokens: usage.get("thoughtTokens").and_then(Value::as_u64),
    }
}
