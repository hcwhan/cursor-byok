//! Gives a mode to user messages that Cursor delivers without one.
use crate::cursor::protocol::{
    proto::agent::v1::{self as pb, agent_client_message::Message, conversation_action::Action},
    run_subagent_type_name,
};

/// Fills the mode of user messages delivered without one.
#[derive(Clone, Copy)]
pub struct MessageModes;

impl MessageModes {
    /// A message with no mode of its own continues in its conversation's mode.
    pub fn fill(&self, message: &mut pb::AgentClientMessage) {
        let (action, conversation) = match &mut message.message {
            Some(Message::RunRequest(request)) if run_subagent_type_name(request).is_none() => {
                let mode = request
                    .conversation_state
                    .as_ref()
                    .map(pb::ConversationStateStructure::mode);
                (request.action.as_mut(), mode)
            }
            Some(Message::ConversationAction(action)) => (Some(action), None),
            _ => return,
        };
        let Some(Action::UserMessageAction(action)) = action.and_then(|it| it.action.as_mut())
        else {
            return;
        };
        let Some(user) = action.user_message.as_mut() else {
            return;
        };
        if user.mode() != pb::AgentMode::Unspecified {
            return;
        }
        let mode = conversation
            .filter(|mode| *mode != pb::AgentMode::Unspecified)
            .unwrap_or(pb::AgentMode::Agent);
        user.set_mode(mode);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        message_id: &str,
        mode: pb::AgentMode,
        conversation: Option<pb::AgentMode>,
    ) -> pb::AgentClientMessage {
        let action = pb::ConversationAction {
            action: Some(Action::UserMessageAction(pb::UserMessageAction {
                user_message: Some(pb::UserMessage {
                    message_id: message_id.into(),
                    mode: mode as i32,
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        pb::AgentClientMessage {
            message: Some(Message::RunRequest(pb::AgentRunRequest {
                action: Some(action),
                conversation_state: conversation.map(|mode| pb::ConversationStateStructure {
                    mode: Some(mode as i32),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        }
    }

    fn mode(message: &pb::AgentClientMessage) -> pb::AgentMode {
        let Some(Message::RunRequest(request)) = &message.message else {
            panic!("not a run request");
        };
        let Some(Action::UserMessageAction(action)) =
            request.action.as_ref().and_then(|it| it.action.as_ref())
        else {
            panic!("not a user message");
        };
        action.user_message.as_ref().unwrap().mode()
    }

    #[test]
    fn a_message_without_a_mode_continues_the_conversations_mode() {
        let modes = MessageModes;
        let mut message = run("a", pb::AgentMode::Unspecified, Some(pb::AgentMode::Ask));
        modes.fill(&mut message);
        assert_eq!(mode(&message), pb::AgentMode::Ask);
        let mut message = run("a", pb::AgentMode::Unspecified, None);
        modes.fill(&mut message);
        assert_eq!(mode(&message), pb::AgentMode::Agent);
    }

    #[test]
    fn a_mode_cursor_sent_itself_is_never_replaced() {
        let modes = MessageModes;
        let mut message = run("a", pb::AgentMode::Plan, None);
        modes.fill(&mut message);
        assert_eq!(mode(&message), pb::AgentMode::Plan);
    }

    #[test]
    fn an_empty_subagent_type_name_still_fills_the_default_mode() {
        let modes = MessageModes;
        let mut message = run("a", pb::AgentMode::Unspecified, Some(pb::AgentMode::Ask));
        let Some(Message::RunRequest(request)) = message.message.as_mut() else {
            panic!("not a run request");
        };
        request.subagent_type_name = Some(String::new());
        modes.fill(&mut message);
        assert_eq!(mode(&message), pb::AgentMode::Ask);
    }
}
