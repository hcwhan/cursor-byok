//! Verifies retired search tool history is preserved by checkpoint encoding and projection.
//! Tool-result replay limits are covered by the unit tests beside `tool_result_replay`.

use std::collections::{BTreeMap, HashSet};

use cursor_server::{
    cursor::{
        checkpoint::messages::{decode, decode_pending, stable_messages, staged_tool_round},
        protocol::proto::agent::v1 as pb,
        tools::{
            runtime::{CursorToolRuntime, ExecContext},
            ToolBatchState, ToolDispatcher,
        },
    },
    model::{
        project_messages, CanonicalMessage, MessageContent, Origin, ProjectedContent, Role,
        ToolCall, ToolCallContent, ToolResult, ToolResultContent, ToolRoundAssistant,
    },
};
use serde_json::json;

const LEGACY_RESULT_BYTES: usize = 64 * 1024;
const LEGACY_PENDING_SEARCH_WIRE: &str = r#"{
  "role": "assistant",
  "content": [{
    "type": "tool-call",
    "toolCallId": "legacy-pending-wire",
    "toolName": "SemanticSearch",
    "args": {"query": "where is the loader"}
  }],
  "id": "1",
  "providerOptions": {
    "cursor": {
      "pendingToolCallStartedAtMs": 42,
      "pendingToolExecutionContracts": {
        "legacy-pending-wire": {
          "toolCallId": "legacy-pending-wire",
          "outerToolName": "SemanticSearch",
          "toolIdentifier": "SEMANTIC_SEARCH_FULL",
          "isDynamic": false,
          "allowedToolNames": ["SemanticSearch"]
        }
      }
    }
  }
}"#;

fn legacy_call(call_id: &str) -> ToolCall {
    ToolCall {
        index: 0,
        call_id: call_id.into(),
        model_call_id: "model:legacy".into(),
        name: "SemanticSearch".into(),
        arguments_text: r#"{"query":"where is the loader"}"#.into(),
        arguments: json!({"query":"where is the loader"}),
        argument_error: None,
    }
}

fn legacy_history(result: &str) -> Vec<CanonicalMessage> {
    vec![
        CanonicalMessage {
            message_id: "legacy-assistant".into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: String::new(),
                thinking: String::new(),
                tool_round_id: Some("legacy-round".into()),
                replay_state: None,
                tool_calls: vec![ToolCallContent {
                    index: 0,
                    call_id: "legacy-call".into(),
                    name: "SemanticSearch".into(),
                    arguments: json!({"query":"where is the loader"}),
                }],
            },
            runtime_event_id: None,
        },
        CanonicalMessage {
            message_id: "legacy-result".into(),
            role: Role::Tool,
            origin: Origin::Tool,
            content: MessageContent::ToolResult(ToolResultContent {
                call_id: "legacy-call".into(),
                name: "SemanticSearch".into(),
                content: result.into(),
                is_error: false,
                provider_parts: Vec::new(),
            }),
            runtime_event_id: None,
        },
    ]
}

#[test]
fn retired_search_history_survives_checkpoint_and_projection_without_rewriting() {
    let result = format!("{}tail-marker", "r".repeat(LEGACY_RESULT_BYTES));
    let wire = stable_messages("", &legacy_history(&result), "model").unwrap();
    assert_eq!(wire.len(), 2);
    let assistant_wire = String::from_utf8(wire[0].clone()).unwrap();
    assert!(assistant_wire.contains("SemanticSearch"));

    let assistant = decode(&wire[0], "decoded-assistant".into()).unwrap();
    let MessageContent::Assistant { tool_calls, .. } = &assistant.content else {
        panic!("expected an assistant tool round");
    };
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].call_id, "legacy-call");
    assert_eq!(tool_calls[0].name, "SemanticSearch");

    let stored_message = decode(&wire[1], "decoded-result".into()).unwrap();
    let MessageContent::ToolResult(stored) = &stored_message.content else {
        panic!("expected a stored tool result");
    };
    assert_eq!(stored.call_id, "legacy-call");
    assert_eq!(stored.name, "SemanticSearch");
    assert_eq!(stored.content, result);

    let projected = project_messages(&[assistant, stored_message]).unwrap();
    let ProjectedContent::Assistant { calls, .. } = &projected[0].content else {
        panic!("expected a projected assistant tool round");
    };
    assert_eq!(calls[0].name, "SemanticSearch");
    let ProjectedContent::ToolResult(replayed) = &projected[1].content else {
        panic!("expected a projected tool result");
    };
    assert_eq!(replayed.name, "SemanticSearch");
    assert_eq!(replayed.content, result);
    assert_eq!(replayed.content.len(), result.len());
}

#[test]
fn retired_search_pending_encoder_uses_generic_identifier() {
    let assistant = ToolRoundAssistant {
        text: String::new(),
        thinking: String::new(),
        model_call_id: "model:legacy".into(),
        replay_state: None,
    };
    let calls = vec![legacy_call("legacy-pending")];
    let pending = staged_tool_round(
        &assistant,
        &calls,
        "model",
        &["SemanticSearch".into()],
        &HashSet::new(),
        42,
    )
    .unwrap();
    let wire: serde_json::Value = serde_json::from_str(&pending).unwrap();
    let contract =
        &wire["providerOptions"]["cursor"]["pendingToolExecutionContracts"]["legacy-pending"];
    assert_eq!(contract["outerToolName"], "SemanticSearch");
    assert_eq!(contract["toolIdentifier"], "SEMANTIC_SEARCH");
    assert_ne!(contract["toolIdentifier"], "SEMANTIC_SEARCH_FULL");
}

async fn retired_call_result(call: ToolCall) -> ToolResult {
    let dispatcher = ToolDispatcher::new(CursorToolRuntime::default());
    let completed = HashSet::new();
    let started = HashSet::new();
    let context = ExecContext {
        conversation_id: "legacy-conversation".into(),
        os_version: "linux 6.8".into(),
        ..Default::default()
    };
    let call_id = call.call_id.clone();
    let dispatched = dispatcher
        .start_batch(
            &[call],
            ToolBatchState {
                completed: &completed,
                started: &started,
                response_text: "",
                response_thinking: "",
            },
            &[],
            &BTreeMap::new(),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(dispatched.len(), 1);
    assert!(dispatched[0].messages.iter().all(|message| {
        !matches!(
            message.message.as_ref(),
            Some(pb::agent_server_message::Message::ExecServerMessage(_))
        )
    }));
    let result = dispatched[0]
        .completion
        .as_ref()
        .expect("a retired call must complete as a tool error")
        .result();
    assert_eq!(result.call_id, call_id);
    assert!(result.is_error);
    assert!(result
        .content
        .contains("Tool \"SemanticSearch\" is not available in this Cursor BYOK version."));
    assert!(result
        .content
        .contains("not part of the current advertised tool set"));
    result.clone()
}

#[tokio::test]
async fn legacy_pending_search_wire_decodes_and_fails_as_unavailable() {
    let recovered = decode_pending(LEGACY_PENDING_SEARCH_WIRE).unwrap();
    assert_eq!(recovered.calls.len(), 1);
    let call = recovered.calls[0].clone();
    assert_eq!(call.call_id, "legacy-pending-wire");
    assert_eq!(call.name, "SemanticSearch");
    assert_eq!(call.arguments, json!({"query":"where is the loader"}));

    let result = retired_call_result(call).await;
    assert_eq!(result.call_id, "legacy-pending-wire");
}

#[tokio::test]
async fn retired_search_call_completes_as_a_generic_unavailable_tool() {
    let result = retired_call_result(legacy_call("legacy-pending-call")).await;
    assert_eq!(result.call_id, "legacy-pending-call");
}
