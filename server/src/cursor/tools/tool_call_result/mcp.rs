//! Converts MCP completions into Tool results.
//! Canonical failures produced before an MCP request reaches the Cursor client.

use crate::{
    cursor::{protocol::proto::agent::v1 as pb, tools::codec},
    model::{ToolCall, ToolResult},
    Result,
};

use super::{now_ms, ToolCompletion};

pub(crate) fn failure(call: &ToolCall, error: String) -> Result<ToolCompletion> {
    let server = call
        .arguments
        .get("server")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let tool_name = call
        .arguments
        .get("toolName")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let raw_args = call
        .arguments
        .get("arguments")
        .and_then(serde_json::Value::as_object);
    let card = crate::cursor::tools::devtools::card_presentation(server, tool_name, raw_args);
    let (display_name, rendered_tool_name, arguments, description) = match card {
        Some(card) => (
            card.display_name,
            card.tool_name,
            codec::json_object_to_prost(&card.args),
            Some(card.description),
        ),
        None => (
            format!("{server}-{tool_name}"),
            tool_name.into(),
            raw_args
                .map(codec::json_object_to_prost)
                .unwrap_or_default(),
            call.arguments
                .get("description")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
        ),
    };
    Ok(ToolCompletion::new(
        call,
        now_ms(),
        ToolResult {
            call_id: call.call_id.clone(),
            content: error.clone(),
            is_error: true,
            parts: Vec::new(),
            image: None,
        },
        pb::tool_call::Tool::McpToolCall(pb::McpToolCall {
            args: Some(pb::McpArgs {
                name: display_name,
                args: arguments,
                tool_call_id: call.call_id.clone(),
                provider_identifier: server.into(),
                tool_name: rendered_tool_name,
                server_identifier: server.into(),
                ..Default::default()
            }),
            result: Some(pb::McpToolResult {
                result: Some(pb::mcp_tool_result::Result::Error(pb::McpToolError {
                    error,
                    read_tool_def_reminder: String::new(),
                })),
            }),
            description,
        }),
    ))
}
