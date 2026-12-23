//! Projects a stored conversation onto the events a live turn emits, so the
//! UI renders both the same way.

use jcode_sdk::api::HistoryMessage;
use jcode_sdk::transcript::user_prompt_text;
use serde_json::{Value, json};

use super::{USER_INPUT_MARKER, is_eht_preamble};
use crate::event::{MAX_TOOL_DETAIL_BYTES, ToolBlock};
use crate::plan_mode::{EHT_PLAN_TOOL, as_proposal};
use crate::skill_state::is_step_prompt;
use crate::tools::{EHT_HTML_TOOL, as_blocks};
use crate::types::VisibilityCategory;

/// jcode marks each line of stored reasoning with these around the text.
const REASONING: (&str, &str) = ("*\u{2063}", "\u{2063}*");

/// The `(event, payload)` pairs of the most recent rows that fit in `limit`
/// bytes, oldest first.
pub(super) fn events(
    session_ref: &str,
    messages: &[HistoryMessage],
    limit: usize,
) -> Vec<(&'static str, Value)> {
    let mut size = 0;
    let recent = messages.iter().rev().take_while(|message| {
        size += match message.tool {
            Some(_) => message.content.len().min(MAX_TOOL_DETAIL_BYTES),
            None => message.content.len(),
        };
        size <= limit
    });
    let start = messages.len() - recent.count();
    // One long last row is still better than an empty transcript.
    let start = start.min(messages.len().saturating_sub(1));
    let mut events = Vec::new();
    for message in &messages[start..] {
        message_events(session_ref, message, &mut events);
    }
    events
}

fn message_events(
    session_ref: &str,
    message: &HistoryMessage,
    events: &mut Vec<(&'static str, Value)>,
) {
    let mut stream = |mut payload: Value| {
        payload["sessionRef"] = json!(session_ref);
        events.push(("stream", payload));
    };
    match message.role.as_str() {
        "user" | "jarvis_user" => {
            if let Some(text) = entered_text(&message.content) {
                events.push(("prompt", json!({"sessionRef": session_ref, "text": text})));
            }
        }
        "assistant" => {
            let (thought, answer) = split_reasoning(&message.content);
            for (category, text) in [
                (VisibilityCategory::Thought, thought.as_str()),
                (VisibilityCategory::UserOutput, answer),
            ] {
                if !text.is_empty() {
                    stream(json!({"category": category, "text": text}));
                }
            }
        }
        "error" => stream(json!({"error": true, "text": message.content})),
        "tool" => {
            let (id, name, input) = message.tool.as_ref().map_or_else(
                || (String::new(), "tool", &Value::Null),
                |tool| (tool.id.clone(), tool.name.as_str(), &tool.input),
            );
            // The stored row has no failure flag, only jcode's wording.
            let error = message.content.strip_prefix("Error: ");
            let output = if error.is_some() {
                ""
            } else {
                &message.content
            };
            stream(json!({"tool": ToolBlock::restored(id, name, input, output, error)}));
            if error.is_none()
                && let Some((event, mut payload)) = card(name, input)
            {
                payload["sessionRef"] = json!(session_ref);
                events.push((event, payload));
            }
        }
        // Notices of the daemon. A live turn does not show them either.
        _ => {}
    }
}

fn card(name: &str, input: &Value) -> Option<(&'static str, Value)> {
    match name {
        EHT_HTML_TOOL => Some(("tool.html", json!({"blocks": as_blocks(input).ok()?}))),
        EHT_PLAN_TOOL => {
            let plan = as_proposal(input).ok()?;
            Some((
                "tool.plan",
                json!({"title": plan.title, "html": plan.html, "options": plan.options}),
            ))
        }
        _ => None,
    }
}

/// What the user typed, without what EHT and jcode added for the model.
/// `None` for a message that no user entered.
fn entered_text(content: &str) -> Option<&str> {
    let mut text = user_prompt_text(content)?;
    if is_step_prompt(text) {
        return None;
    }
    while is_eht_preamble(text)
        && let Some((_, entered)) = text.split_once(USER_INPUT_MARKER)
    {
        text = entered;
    }
    Some(text)
}

/// Stored reasoning comes before the answer, one marked line per line.
fn split_reasoning(content: &str) -> (String, &str) {
    let mut thought = String::new();
    let mut rest = content;
    while let Some((line, after)) = rest.split_once('\n') {
        let marked = line
            .trim_end()
            .strip_prefix(REASONING.0)
            .and_then(|line| line.strip_suffix(REASONING.1));
        match marked {
            Some(line) => {
                let mut escaped = false;
                thought.extend(line.chars().filter(|c| {
                    escaped = *c == '\\' && !escaped;
                    !escaped
                }));
                thought.push('\n');
            }
            None if line.is_empty() && !thought.is_empty() => thought.push('\n'),
            None => break,
        }
        rest = after;
    }
    thought.truncate(thought.trim_end().len());
    (thought, rest)
}
