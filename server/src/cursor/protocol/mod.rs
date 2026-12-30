//! Exposes Cursor wire protocol primitives outside the Tool protocol.

pub mod connect;
pub mod events;
pub mod json_stream;
pub mod proto;

use proto::agent::v1 as pb;

/// Returns the non-empty subagent type name carried by a Cursor Run request.
pub fn run_subagent_type_name(request: &pb::AgentRunRequest) -> Option<&str> {
    request
        .subagent_type_name
        .as_deref()
        .filter(|name| !name.is_empty())
}
