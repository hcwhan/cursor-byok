//! Selects and projects the MCP tools available to Minimal Mode.
use std::collections::HashSet;

use crate::{
    cursor::{protocol::proto::agent::v1 as pb, tools::runtime::McpRoutes},
    Result,
};

use super::context::{self, McpTools};

pub(super) fn tools(
    request: &pb::AgentRunRequest,
    context: &mut pb::RequestContext,
) -> Result<(McpTools, McpRoutes)> {
    let mut tools = McpTools::new();
    for wire in context::advertised_mcp(request, context).filter(|wire| {
        is_search_server(&wire.provider_identifier) || from_workspace_extension(&wire.name)
    }) {
        context::insert_mcp_tool(&mut tools, wire)?;
    }

    // Direct definitions take precedence over descriptions of the same tools.
    let direct = tools
        .values()
        .map(|(wire, _)| (wire.provider_identifier.clone(), wire.tool_name.clone()))
        .collect::<HashSet<_>>();
    let descriptors = context
        .mcp_meta_tool_options
        .take()
        .unwrap_or_default()
        .mcp_descriptors;
    let mut routes = McpRoutes::new();
    for server in descriptors.into_iter().filter(|server| {
        is_search_server(&server.server_identifier)
            || from_workspace_extension(&server.server_identifier)
    }) {
        for tool in &server.tools {
            if tool.tool_name.trim().is_empty() {
                continue;
            }
            if direct.contains(&(server.server_identifier.clone(), tool.tool_name.clone()))
                || direct.contains(&(server.server_name.clone(), tool.tool_name.clone()))
            {
                continue;
            }
            // A file-only definition cannot be advertised as a provider function
            // before Cursor supplies its schema.
            let Some(schema) = context::mcp_input_schema(tool) else {
                continue;
            };
            let route = context::mcp_route(&server, tool);
            let wire = pb::McpToolDefinition {
                name: route.name.clone(),
                provider_identifier: route.provider_identifier.clone(),
                tool_name: route.tool_name.clone(),
                description: route.description.clone(),
                input_schema_json: Some(schema),
                ..Default::default()
            };
            context::insert_mcp_tool(&mut tools, &wire)?;
            routes.insert(
                (server.server_identifier.clone(), tool.tool_name.clone()),
                route,
            );
        }
    }
    context.custom_subagents.clear();
    Ok((tools, routes))
}

fn is_search_server(id: &str) -> bool {
    matches!(
        id,
        "semble" | "byok-semantic" | "workspace-symbols" | "byok-workspace-symbols"
    ) || id.starts_with("extension-symbols-")
        || id.starts_with("extension-semantic-")
}

fn from_workspace_extension(id: &str) -> bool {
    id.starts_with("user-cursor-byok.byok-workspace-symbols-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_mode_ignores_client_announced_desktop_tool_descriptors() {
        let request = pb::AgentRunRequest::default();
        let descriptor = crate::cursor::tools::local_run::descriptor();
        assert!(!descriptor.tools.is_empty());
        // Client announcements cannot enable the desktop tools on their own.
        let mut context = pb::RequestContext {
            mcp_meta_tool_options: Some(pb::McpMetaToolOptions {
                mcp_descriptors: vec![descriptor.clone()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let (desktop_tools, routes) = tools(&request, &mut context).unwrap();
        assert!(desktop_tools.is_empty() && routes.is_empty());
    }
}
