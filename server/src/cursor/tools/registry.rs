//! Owns the static Cursor Tool schema catalog and mode-specific selections.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

use crate::{model::ToolDefinition, Error, Result};

#[derive(Deserialize)]
struct Manifest {
    tools: Vec<String>,
}

pub(crate) struct ToolRegistry {
    tools: HashMap<String, ToolDefinition>,
}

impl ToolRegistry {
    pub(crate) fn parse(json: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(json)?;
        let tools = value
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Config("tools.json is missing tools".into()))?
            .iter()
            .map(parse_tool)
            .map(|result| result.map(|tool| (tool.name.clone(), tool)))
            .collect::<Result<HashMap<_, _>>>()?;
        Ok(Self { tools })
    }

    pub(crate) fn select_json(&self, manifest: &str) -> Result<Vec<ToolDefinition>> {
        let manifest: Manifest = serde_json::from_str(manifest)?;
        manifest
            .tools
            .iter()
            .map(|name| {
                self.tools.get(name).cloned().ok_or_else(|| {
                    Error::Config(format!("tool manifest references unknown schema: {name}"))
                })
            })
            .collect()
    }
}

fn parse_tool(tool: &Value) -> Result<ToolDefinition> {
    let function = tool
        .get("function")
        .ok_or_else(|| Error::Config("tool is missing function".into()))?;
    Ok(ToolDefinition {
        name: function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Config("tool is missing name".into()))?
            .into(),
        description: function
            .get("description")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Config("tool is missing description".into()))?
            .into(),
        parameters: function
            .get("parameters")
            .cloned()
            .ok_or_else(|| Error::Config("tool is missing parameters".into()))?,
    })
}
