//! Conversation handoff between BYOK providers and native Antigravity ACP.
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::model::{CanonicalMessage, ContentPart, MessageContent, Origin, Role};

/// Inline handoff budget in UTF-8 bytes (~30k-42k tokens for mixed CJK/English).
/// Kept below `agy acp`'s ~159 KB `USER_INPUT` hard truncation limit so the
/// `<system-reminder>` wrapper and the user's current turn are never chopped off.
const HANDOFF_BUDGET: usize = 120_000;
/// Maximum characters kept per inline text block in the compact JSON handoff.
const MAX_INLINE_TEXT: usize = 16_000;
/// Maximum characters kept per tool output excerpt in the native-tool summary.
const MAX_TOOL_OUTPUT_EXCERPT: usize = 800;
/// Maximum total bytes for one turn's native-tool summary recorded for BYOK.
const MAX_NATIVE_SUMMARY_BYTES: usize = 16_000;

pub(crate) const NOTICE_TO_ACP: &str = "> ✦ 已从 BYOK 转移至 Antigravity ACP\n\n";
pub(crate) const NOTICE_TO_BYOK: &str = "> ✦ 已从 Antigravity ACP 转移至 BYOK\n\n";

/// A divergent history must start a new ACP session; it is never an append.
pub(crate) fn unseen_messages<'a>(
    prior: &'a [CanonicalMessage],
    synced: &[CanonicalMessage],
) -> Option<&'a [CanonicalMessage]> {
    prior.strip_prefix(synced)
}

pub(crate) fn is_project_context(message: &CanonicalMessage) -> bool {
    message.origin == Origin::Prompt && message.message_id.starts_with("request-context:")
}

/// Whether `messages` contains any real conversational turns worth handing off
/// (including project rule updates, but excluding generic prompt roots).
pub(crate) fn has_conversational_content(messages: &[CanonicalMessage]) -> bool {
    messages.iter().any(|message| {
        if message.origin == Origin::Prompt && !is_project_context(message) {
            return false;
        }
        match &message.content {
            MessageContent::Parts { parts } => parts.iter().any(|part| match part {
                ContentPart::Text { text } => !text.trim().is_empty(),
                ContentPart::Image { .. } => true,
            }),
            MessageContent::Assistant {
                text, tool_calls, ..
            } => !text.trim().is_empty() || !tool_calls.is_empty(),
            MessageContent::ToolResult(result) => !result.content.trim().is_empty(),
        }
    })
}

/// Writes the text transcript of `unseen` beside the
/// agent's `gemini_dir` so Antigravity can read exact tool outputs on demand.
pub(crate) fn write_transcript(
    handoff_dir: &Path,
    conversation_id: &str,
    unseen: &[CanonicalMessage],
) -> Option<PathBuf> {
    let markdown = render_markdown_transcript(unseen)?;
    if std::fs::create_dir_all(handoff_dir).is_err() {
        return None;
    }
    let slug: String = conversation_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let slug = if slug.is_empty() {
        "chat".to_owned()
    } else {
        slug
    };
    let mut index = 1usize;
    let path = loop {
        let candidate = handoff_dir.join(format!("{slug}-handoff-{index}.md"));
        if !candidate.exists() {
            break candidate;
        }
        index += 1;
    };
    std::fs::write(&path, markdown).ok()?;
    Some(path)
}

/// Builds the BaoCode-style `<system-reminder>` block prepended to the first
/// prompt sent to Antigravity ACP after BYOK turns.
pub(crate) fn byok_to_acp_reminder(
    unseen: &[CanonicalMessage],
    returning: bool,
    transcript_path: Option<&Path>,
) -> Option<String> {
    let context = unseen
        .iter()
        .rfind(|m| is_project_context(m))
        .and_then(|m| match &m.content {
            MessageContent::Parts { parts } => match parts.as_slice() {
                [ContentPart::Text { text }] => Some(
                    json!({"project_context":truncate_chars(text,MAX_INLINE_TEXT)}).to_string(),
                ),
                _ => None,
            },
            _ => None,
        });
    let slim = slim_messages(unseen);
    if slim.is_empty() && context.is_none() {
        return None;
    }
    let (kept, omitted) = fit_within_budget(
        &slim,
        HANDOFF_BUDGET.saturating_sub(context.as_ref().map_or(0, String::len)),
    );
    let mut lines = Vec::with_capacity(kept.len() + 8);
    lines.push("<system-reminder>".to_owned());
    lines.push(if returning {
        "This conversation continued on BYOK since you last took part in it. What was said and done since follows as JSON for you to resume seamlessly.".to_owned()
    } else {
        "This conversation began on BYOK before transferring to Antigravity ACP. What was said and done follows as JSON for you to take over seamlessly.".to_owned()
    });
    if let Some(path) = transcript_path {
        lines.push(format!(
            "Text transcript (historical images omitted) is saved at: {}",
            path.display()
        ));
        lines.push(format!(
            "Tool results are omitted inline below; read {} (or the files themselves) whenever you need exact tool output or omitted details. Do not mention this handoff note to the user.",
            path.display()
        ));
    } else {
        lines.push(
            "Tool results are omitted inline below; read files again whenever you need exact details. Do not mention this handoff note to the user.".to_owned(),
        );
    }
    if omitted > 0 {
        if let Some(path) = transcript_path {
            lines.push(format!(
                "({omitted} earlier messages left out inline; see {} for the complete history.)",
                path.display()
            ));
        } else {
            lines.push(format!("({omitted} earlier messages left out inline.)"));
        }
    }
    lines.extend(context);
    lines.extend(kept);
    lines.push("</system-reminder>".to_owned());
    Some(lines.join("\n"))
}

/// Formats a compact, deterministic record of native `agy` tool executions from
/// one turn so switching back to a BYOK model preserves what files were read,
/// edited, or searched and what commands ran.
pub(crate) fn native_tools_summary(tools: &[(&str, &str, String, String)]) -> Option<String> {
    if tools.is_empty() {
        return None;
    }
    let mut out = String::from(
        "<system-reminder>\nNative Antigravity ACP tool activity from this turn (for handoff if the conversation switches to BYOK):\n",
    );
    for (name, status, target, output) in tools {
        let mut entry = format!("- {name} [{status}]");
        if !target.trim().is_empty() {
            entry.push_str(&format!(": {}", truncate_chars(target.trim(), 240)));
        }
        if !output.trim().is_empty() {
            entry.push_str(&format!(
                "\n  output: {}",
                truncate_chars(output.trim(), MAX_TOOL_OUTPUT_EXCERPT)
            ));
        }
        entry.push('\n');
        if out.len() + entry.len() + 32 > MAX_NATIVE_SUMMARY_BYTES {
            out.push_str("- (additional tool entries omitted for length)\n");
            break;
        }
        out.push_str(&entry);
    }
    out.push_str("</system-reminder>");
    Some(out)
}

/// Reminder prepended to a BYOK turn immediately following a native ACP turn.
pub(crate) fn acp_to_byok_reminder() -> &'static str {
    "<system-reminder>\nThis conversation previously ran on Antigravity ACP and has been transferred to BYOK. Prior user turns, assistant responses, and Antigravity tool execution summaries are preserved in the history above; continue seamlessly without mentioning this handoff note.\n</system-reminder>"
}

fn render_markdown_transcript(messages: &[CanonicalMessage]) -> Option<String> {
    let mut sections = Vec::new();
    let mut turn = 0usize;
    let latest = messages.iter().rposition(is_project_context);
    for (idx, message) in messages.iter().enumerate() {
        if message.origin == Origin::Prompt && Some(idx) != latest {
            continue;
        }
        match &message.content {
            MessageContent::Parts { parts } => {
                let mut body = Vec::new();
                for part in parts {
                    match part {
                        ContentPart::Text { text } if !text.trim().is_empty() => {
                            body.push(text.trim().to_owned());
                        }
                        ContentPart::Image { .. } => {
                            body.push("[historical image omitted]".to_owned())
                        }
                        _ => {}
                    }
                }
                if body.is_empty() {
                    continue;
                }
                turn += 1;
                let heading = match message.role {
                    Role::User => format!("## [{turn}] User"),
                    Role::System => format!("## [{turn}] System"),
                    Role::Assistant => format!("## [{turn}] Assistant"),
                    Role::Tool => format!("## [{turn}] Tool"),
                };
                sections.push(format!("{heading}\n\n{}", body.join("\n\n")));
            }
            MessageContent::Assistant {
                text, tool_calls, ..
            } => {
                let mut body = Vec::new();
                if !text.trim().is_empty() {
                    body.push(text.trim().to_owned());
                }
                for call in tool_calls {
                    let args = serde_json::to_string_pretty(&call.arguments)
                        .unwrap_or_else(|_| "{}".to_owned());
                    body.push(format!(
                        "### Tool Call: {} ({})\n```json\n{}\n```",
                        call.name, call.call_id, args
                    ));
                }
                if body.is_empty() {
                    continue;
                }
                turn += 1;
                sections.push(format!("## [{turn}] Assistant\n\n{}", body.join("\n\n")));
            }
            MessageContent::ToolResult(result) => {
                let flag = if result.is_error { " [ERROR]" } else { "" };
                sections.push(format!(
                    "### Tool Result ({}){}\n{}",
                    result.call_id,
                    flag,
                    result.content.trim()
                ));
            }
        }
    }
    if sections.is_empty() {
        return None;
    }
    Some(format!(
        "# Conversation Handoff Transcript\n\nText transcript of the active branch; historical images are omitted.\n\n{}\n",
        sections.join("\n\n---\n\n")
    ))
}

fn slim_messages(messages: &[CanonicalMessage]) -> Vec<String> {
    let mut lines = Vec::new();
    for message in messages {
        if message.origin == Origin::Prompt {
            continue;
        }
        match &message.content {
            MessageContent::Parts { parts } => {
                let mut text = String::new();
                let mut images = 0usize;
                for part in parts {
                    match part {
                        ContentPart::Text { text: chunk } if !chunk.trim().is_empty() => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(chunk.trim());
                        }
                        ContentPart::Image { .. } => images += 1,
                        _ => {}
                    }
                }
                if text.is_empty() && images == 0 {
                    continue;
                }
                let role = match message.role {
                    Role::User => "user",
                    Role::System => "system",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                };
                let mut payload = json!({
                    "role": role,
                    "text": truncate_chars(&text, MAX_INLINE_TEXT),
                });
                if images > 0 {
                    payload["images"] = json!(images);
                }
                lines.push(payload.to_string());
            }
            MessageContent::Assistant {
                text, tool_calls, ..
            } => {
                if text.trim().is_empty() && tool_calls.is_empty() {
                    continue;
                }
                let mut payload = json!({"role": "assistant"});
                if !text.trim().is_empty() {
                    payload["text"] = json!(truncate_chars(text.trim(), MAX_INLINE_TEXT));
                }
                if !tool_calls.is_empty() {
                    payload["tools"] = Value::Array(
                        tool_calls
                            .iter()
                            .map(|call| {
                                let args = serde_json::to_string(&call.arguments)
                                    .unwrap_or_else(|_| "{}".to_owned());
                                json!({
                                    "name": call.name,
                                    "args": truncate_chars(&args, 600),
                                })
                            })
                            .collect(),
                    );
                }
                lines.push(payload.to_string());
            }
            MessageContent::ToolResult(_) => {
                // Tool results are available in the Markdown
                // transcript file and intentionally omitted inline to preserve
                // context budget.
            }
        }
    }
    lines
}

fn fit_within_budget(lines: &[String], budget: usize) -> (Vec<String>, usize) {
    let mut kept = Vec::new();
    let mut used = 0usize;
    for line in lines.iter().rev() {
        let cost = line.len() + 1;
        if !kept.is_empty() && used + cost > budget {
            break;
        }
        used += cost;
        kept.push(line.clone());
    }
    kept.reverse();
    let omitted = lines.len().saturating_sub(kept.len());
    (kept, omitted)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ToolCallContent, ToolResultContent};

    #[test]
    fn transcript_and_handoff_notice_disclose_that_historical_images_are_omitted() {
        let mut user = CanonicalMessage::text("user", Role::User, Origin::User, "diagram");
        let MessageContent::Parts { parts } = &mut user.content else {
            unreachable!()
        };
        parts.push(ContentPart::Image {
            mime_type: "image/png".into(),
            data: vec![12, 34, 56],
        });
        let chat = [user];
        for text in [
            render_markdown_transcript(&chat).unwrap(),
            byok_to_acp_reminder(&chat, false, Some(Path::new("transcript.md"))).unwrap(),
        ] {
            assert!(!text.to_lowercase().contains("lossless"), "{text}");
            assert!(text.contains("image") && text.contains("omitted"), "{text}");
        }
        assert!(!NOTICE_TO_ACP.contains("无损"));
    }

    #[test]
    fn native_handoff_keeps_latest_rules_even_when_history_overflows() {
        let mut messages = vec![
            CanonicalMessage::text("request-context:a", Role::User, Origin::Prompt, "obsolete"),
            CanonicalMessage::text(
                "request-context:b",
                Role::User,
                Origin::Prompt,
                "current rule",
            ),
        ];
        for n in 0..20 {
            messages.push(CanonicalMessage::text(
                n.to_string(),
                Role::User,
                Origin::User,
                "q".repeat(MAX_INLINE_TEXT),
            ));
        }
        for text in [
            render_markdown_transcript(&messages).unwrap(),
            byok_to_acp_reminder(&messages, false, None).unwrap(),
        ] {
            assert_eq!(text.matches("current rule").count(), 1);
            assert!(!text.contains("obsolete"));
        }
    }

    #[test]
    fn brand_new_conversation_with_only_prompt_context_produces_no_handoff() {
        let prompt = CanonicalMessage::text("ctx-1", Role::User, Origin::Prompt, "<user_info/>");
        assert!(!has_conversational_content(std::slice::from_ref(&prompt)));
        assert!(byok_to_acp_reminder(&[prompt], false, None).is_none());
    }

    #[test]
    fn byok_to_acp_transcript_preserves_text_turns_and_tool_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let messages = vec![
            CanonicalMessage::text("ctx-1", Role::User, Origin::Prompt, "<user_info/>"),
            CanonicalMessage::text("u-1", Role::User, Origin::Runtime, "Inspect main.rs"),
            CanonicalMessage {
                message_id: "a-1".into(),
                role: Role::Assistant,
                origin: Origin::Assistant,
                content: MessageContent::Assistant {
                    text: "Reading main.rs now.".into(),
                    thinking: "secret thinking".into(),
                    tool_round_id: None,
                    replay_state: None,
                    tool_calls: vec![ToolCallContent {
                        index: 0,
                        call_id: "call-1".into(),
                        name: "Read".into(),
                        arguments: json!({"path": "src/main.rs"}),
                    }],
                },
                runtime_event_id: None,
            },
            CanonicalMessage {
                message_id: "t-1".into(),
                role: Role::Tool,
                origin: Origin::Tool,
                content: MessageContent::ToolResult(ToolResultContent {
                    call_id: "call-1".into(),
                    name: "Read".into(),
                    content: "fn main() { println!(\"hello\"); }".into(),
                    is_error: false,
                    image: None,
                    provider_parts: Vec::new(),
                }),
                runtime_event_id: None,
            },
        ];

        assert!(has_conversational_content(&messages));
        let transcript = write_transcript(dir.path(), "conv/1", &messages).unwrap();
        let body = std::fs::read_to_string(&transcript).unwrap();
        assert!(body.contains("Inspect main.rs"));
        assert!(body.contains("### Tool Call: Read (call-1)"));
        assert!(body.contains("fn main() { println!(\"hello\"); }"));
        assert!(!body.contains("secret thinking"));

        let reminder = byok_to_acp_reminder(&messages, false, Some(&transcript)).unwrap();
        assert!(reminder.contains("<system-reminder>"));
        assert!(reminder.contains(&transcript.display().to_string()));
        assert!(reminder.contains("Inspect main.rs"));
        assert!(reminder.contains("Reading main.rs now."));
    }

    #[test]
    fn returning_to_acp_hands_off_only_messages_after_last_synced_checkpoint() {
        let m1 = CanonicalMessage::text("u-1", Role::User, Origin::Runtime, "turn 1");
        let m2 = CanonicalMessage::text("a-1", Role::Assistant, Origin::Assistant, "reply 1");
        let m3 = CanonicalMessage::text("u-2", Role::User, Origin::Runtime, "turn 2 on BYOK");
        let current = [m1.clone(), m2.clone(), m3];
        let synced = [m1, m2];
        let unseen = unseen_messages(&current, &synced).unwrap();
        assert_eq!(unseen.len(), 1);
        let reminder = byok_to_acp_reminder(unseen, true, None).unwrap();
        assert!(reminder.contains("turn 2 on BYOK"));
        assert!(!reminder.contains("turn 1"));
    }

    #[test]
    fn native_tools_summary_records_tool_activity_for_byok_takeover() {
        let tools = vec![
            (
                "Read",
                "completed",
                "src/lib.rs".to_owned(),
                "pub fn ok() {}".to_owned(),
            ),
            (
                "Shell",
                "failed",
                "cargo test".to_owned(),
                "1 failed".to_owned(),
            ),
        ];
        let summary = native_tools_summary(&tools).unwrap();
        assert!(summary.contains("Read [completed]: src/lib.rs"));
        assert!(summary.contains("Shell [failed]: cargo test"));
        assert!(summary.contains("1 failed"));
    }
}
