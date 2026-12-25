//! Publishes the built-in MCP directory for running commands on the user's desktop.

use serde::Deserialize;
use serde_json::Value;
use std::sync::LazyLock;

use crate::cursor::protocol::proto::agent::v1 as pb;

pub(crate) const SERVER: &str = "cursor-local-run";

#[derive(Deserialize)]
struct Tool {
    name: String,
    description: String,
    schema: Value,
}

static TOOLS: LazyLock<Vec<pb::McpToolDescriptor>> = LazyLock::new(|| {
    let tools: Vec<Tool> =
        serde_json::from_str(include_str!("../../../prompt/cursor/local_run.json"))
            .expect("built-in local_run catalog must be valid JSON");
    tools
        .into_iter()
        .map(|tool| pb::McpToolDescriptor {
            tool_name: tool.name,
            description: Some(tool.description),
            input_schema_json: Some(tool.schema.to_string()),
            ..Default::default()
        })
        .collect()
});

/// Card titles are presentation only; never substitute them for MCP dispatch names.
pub(crate) fn card_title(server: &str, tool: &str) -> Option<&'static str> {
    (server == SERVER && tool == "local_run").then_some("在本机运行命令")
}

/// Presentation metadata for a `local_run` tool card. Never used for dispatch.
pub(crate) struct CardPresentation {
    pub(crate) tool_name: String,
    pub(crate) display_name: String,
    pub(crate) description: String,
    pub(crate) args: serde_json::Map<String, Value>,
}

pub(crate) fn card_presentation(
    server: &str,
    tool: &str,
    arguments: Option<&serde_json::Map<String, Value>>,
) -> Option<CardPresentation> {
    let display_name = card_title(server, tool)?;
    Some(CardPresentation {
        tool_name: tool.into(),
        display_name: display_name.into(),
        description: display_name.into(),
        args: arguments.cloned().unwrap_or_default(),
    })
}

pub(crate) fn is_local_run_call(call: &crate::model::ToolCall) -> bool {
    super::normalized(&call.name) == "callmcptool"
        && call.arguments.get("server").and_then(Value::as_str) == Some(SERVER)
        && call.arguments.get("toolName").and_then(Value::as_str) == Some("local_run")
}

/// Renders a `local_run` call as a native `ShellToolCall` so Grok Build shows
/// the terminal icon, command header, local directory badge, and native
/// terminal output instead of raw MCP JSON.
pub(crate) fn local_run_shell_call(
    call: &crate::model::ToolCall,
    result: Option<pb::ShellResult>,
) -> pb::ShellToolCall {
    let args = call.arguments.get("arguments").and_then(Value::as_object);
    let command = args
        .and_then(|map| map.get("command"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let working_directory = args
        .and_then(|map| map.get("cwd"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let description = Some(local_run_label(&working_directory));
    pb::ShellToolCall {
        description: description.clone(),
        args: Some(pb::ShellArgs {
            command,
            working_directory,
            description,
            tool_call_id: call.call_id.clone(),
            ..Default::default()
        }),
        result,
    }
}

fn local_run_label(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return "本机终端".into();
    }
    let display = dirs::home_dir()
        .and_then(|home| {
            let home_str = home.to_string_lossy();
            trimmed.strip_prefix(home_str.as_ref()).map(|rest| {
                if rest.is_empty() {
                    "~".to_owned()
                } else {
                    format!("~{rest}")
                }
            })
        })
        .unwrap_or_else(|| trimmed.to_owned());
    format!("本机 · {display}")
}

pub(crate) fn inject(context: &mut pb::RequestContext) {
    let options = context
        .mcp_meta_tool_options
        .get_or_insert_with(Default::default);
    options
        .mcp_descriptors
        .retain(|server| server.server_identifier != SERVER);
    options.mcp_descriptors.push(descriptor());
}

pub(crate) fn descriptor() -> pb::McpDescriptor {
    pb::McpDescriptor {
        server_name: "Cursor Local Run (desktop)".into(),
        server_identifier: SERVER.into(),
        server_use_instructions: Some(include_str!("../../../prompt/cursor/local_run.md").into()),
        tools: TOOLS.clone(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_only_publishes_local_run() {
        let descriptor = descriptor();
        assert_eq!(descriptor.server_identifier, "cursor-local-run");
        assert_eq!(descriptor.server_name, "Cursor Local Run (desktop)");
        let names: Vec<_> = descriptor
            .tools
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect();
        assert_eq!(names, ["local_run"]);
    }
}
