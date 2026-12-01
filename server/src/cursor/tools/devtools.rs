//! Publishes the stable tool directory for BYOK's desktop DevTools MCP.

use serde::Deserialize;
use serde_json::Value;
use std::sync::LazyLock;

use crate::cursor::protocol::proto::agent::v1 as pb;

pub(crate) const SERVER: &str = "cursor-devtools";

#[derive(Deserialize)]
struct Tool {
    name: String,
    description: String,
    schema: Value,
}

static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../prompt/cursor/devtools.json"))
        .expect("built-in DevTools catalog must be valid JSON")
});

/// Card titles are presentation only; never substitute them for MCP dispatch names.
pub(crate) fn card_title(server: &str, tool: &str) -> Option<&'static str> {
    if server != SERVER {
        return None;
    }
    Some(match tool {
        "local_run" => "在本机运行命令",
        "browser_nav" => "打开网页",
        "browser_act" => "操作网页",
        "browser_read" => "读取网页",
        "browser_network" => "检查网络请求",
        "browser_performance" => "分析网页性能",
        "browser_memory" => "检查内存",
        "browser_debug" => "调试网页",
        "browser_sources" => "查看网页源码",
        "browser_element" => "检查网页元素",
        "browser_emulate" => "模拟设备",
        "browser_coverage" => "检查代码覆盖率",
        "browser_intercept" => "管理请求拦截",
        "browser_storage" => "查看网页存储",
        "browser_history" => "查看浏览记录",
        "browser_steps" => "运行浏览器步骤",
        _ => return None,
    })
}

pub(crate) fn has_tool(name: &str) -> bool {
    TOOLS.iter().any(|tool| tool.name == name)
}

pub(crate) fn inject(context: &mut pb::RequestContext) {
    let options = context
        .mcp_meta_tool_options
        .get_or_insert_with(Default::default);
    options
        .mcp_descriptors
        .retain(|server| server.server_identifier != SERVER);
    options.mcp_descriptors.push(pb::McpDescriptor {
        server_name: "Cursor DevTools (desktop)".into(),
        server_identifier: SERVER.into(),
        server_use_instructions: Some(include_str!("../../../prompt/cursor/devtools.md").into()),
        tools: TOOLS
            .iter()
            .map(|tool| pb::McpToolDescriptor {
                tool_name: tool.name.clone(),
                description: Some(tool.description.clone()),
                input_schema_json: Some(tool.schema.to_string()),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
}
