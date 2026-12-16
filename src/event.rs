//! Projection of SDK API events into EHT's stable UI stream contract.

use std::collections::HashMap;

use jcode_sdk::ApiEvent;
use serde_json::Value;

use crate::types::VisibilityCategory;

/// EHT's accumulated turn text limit, retained from the former NDJSON adapter.
pub const MAX_TEXT_BYTES: usize = 512 * 1024;
const MAX_TOOL_DETAIL_BYTES: usize = 2 * 1024;
const ANONYMOUS_MESSAGE: &str = "";

/// One unit of progress for the UI, in emission order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamChunk {
    /// Streamed output for one visibility category.
    Delta {
        category: VisibilityCategory,
        text: String,
    },
    /// A session-scoped custom tool invocation that EHT must execute.
    ToolCall {
        session_id: String,
        call_id: String,
        name: String,
        input: Value,
    },
    /// Terminal completion and accumulated assistant text.
    Done(String),
    /// Terminal failure.
    Error(String),
}

/// Fold streamed assistant messages while projecting SDK events.
///
/// `TextReplace` updates the authoritative accumulated text while remaining an
/// ordinary `stream` delta for compatibility with EHT's existing UI contract.
#[derive(Debug, Default)]
pub struct TurnAccumulator {
    messages: Vec<(String, String)>,
    message_indices: HashMap<String, usize>,
    text_bytes: usize,
    terminal: bool,
}

impl TurnAccumulator {
    /// Apply an SDK event and return its UI-facing contribution, if any.
    pub fn push(&mut self, event: ApiEvent) -> Option<StreamChunk> {
        if self.terminal {
            return None;
        }
        match event {
            ApiEvent::TextDelta {
                text, message_id, ..
            } => {
                if text.is_empty() {
                    return None;
                }
                let index = self.message_index(message_id.as_deref());
                if !self.append(index, &text) {
                    return Some(self.fail());
                }
                Some(delta(VisibilityCategory::UserOutput, text))
            }
            ApiEvent::TextReplace {
                text, message_id, ..
            } => {
                let index = self.message_index(message_id.as_deref());
                self.text_bytes -= self.messages[index].1.len();
                self.messages[index].1.clear();
                if !self.append(index, &text) {
                    return Some(self.fail());
                }
                (!text.is_empty()).then(|| delta(VisibilityCategory::UserOutput, text))
            }
            ApiEvent::ReasoningDelta { text, .. } => {
                non_empty(text).map(|text| delta(VisibilityCategory::Thought, text))
            }
            ApiEvent::ToolStart { name, .. } | ApiEvent::ToolExec { name, .. } => {
                non_empty(name).map(|text| delta(VisibilityCategory::ToolCall, text))
            }
            ApiEvent::ToolInputDelta { delta: text, .. } => {
                non_empty(text).map(|text| delta(VisibilityCategory::ToolCall, text))
            }
            ApiEvent::ToolDone {
                name,
                output,
                error,
                ..
            } => Some(delta(
                VisibilityCategory::ToolCall,
                render_tool_done(&name, &output, error.as_deref()),
            )),
            ApiEvent::ToolCall {
                session_id,
                call_id,
                name,
                input,
            } => Some(StreamChunk::ToolCall {
                session_id,
                call_id,
                name,
                input,
            }),
            ApiEvent::TurnStopped {
                reason, message, ..
            } => Some(self.fail_with(format!("jcode turn stopped ({reason:?}): {message}"))),
            ApiEvent::Error { code, message } => {
                Some(self.fail_with(format!("{code:?}: {message}")))
            }
            ApiEvent::TurnDone { .. } => {
                self.terminal = true;
                Some(StreamChunk::Done(
                    self.messages
                        .iter()
                        .map(|(_, text)| text.as_str())
                        .collect(),
                ))
            }
            _ => None,
        }
    }

    fn message_index(&mut self, message_id: Option<&str>) -> usize {
        let key = message_id.unwrap_or(ANONYMOUS_MESSAGE);
        if let Some(index) = self.message_indices.get(key) {
            return *index;
        }
        let index = self.messages.len();
        self.messages.push((key.to_string(), String::new()));
        self.message_indices.insert(key.to_string(), index);
        index
    }

    fn append(&mut self, index: usize, text: &str) -> bool {
        let Some(total) = self.text_bytes.checked_add(text.len()) else {
            return false;
        };
        if total > MAX_TEXT_BYTES {
            return false;
        }
        self.messages[index].1.push_str(text);
        self.text_bytes = total;
        true
    }

    fn fail(&mut self) -> StreamChunk {
        self.fail_with(format!(
            "the assistant response exceeded the {MAX_TEXT_BYTES}-byte limit"
        ))
    }

    fn fail_with(&mut self, message: String) -> StreamChunk {
        self.terminal = true;
        StreamChunk::Error(message)
    }
}

fn delta(category: VisibilityCategory, text: String) -> StreamChunk {
    StreamChunk::Delta { category, text }
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn render_tool_done(name: &str, output: &str, error: Option<&str>) -> String {
    let detail = error
        .filter(|value| !value.is_empty())
        .or(if output.is_empty() {
            None
        } else {
            Some(output)
        });
    match detail {
        Some(detail) => format!("{name}: {}", one_line(detail)),
        None => name.to_string(),
    }
}

fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.len() <= MAX_TOOL_DETAIL_BYTES {
        return flat;
    }
    let mut end = MAX_TOOL_DETAIL_BYTES;
    while !flat.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &flat[..end])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn sdk_text_events_replace_the_accumulated_message_and_finish_once() {
        let mut turn = TurnAccumulator::default();
        assert!(matches!(
            turn.push(ApiEvent::TextDelta {
                session_id: "s".into(),
                text: "discarded".into(),
                message_id: Some("m".into()),
            }),
            Some(StreamChunk::Delta { .. })
        ));
        turn.push(ApiEvent::TextReplace {
            session_id: "s".into(),
            text: "final".into(),
            message_id: Some("m".into()),
        });
        assert_eq!(
            turn.push(ApiEvent::TurnDone {
                session_id: "s".into(),
                success: None,
                stop_reason: None,
                pending_soft_interrupts: None,
            }),
            Some(StreamChunk::Done("final".into()))
        );
        assert_eq!(
            turn.push(ApiEvent::TurnDone {
                session_id: "s".into(),
                success: None,
                stop_reason: None,
                pending_soft_interrupts: None,
            }),
            None
        );
    }

    #[test]
    fn tool_result_details_are_bounded_single_line_text() {
        assert_eq!(
            render_tool_done("bash", "line one\nline two", None),
            "bash: line one line two"
        );
        let long = "x".repeat(MAX_TOOL_DETAIL_BYTES + 1);
        assert_eq!(
            render_tool_done("bash", &long, None).len(),
            "bash: ".len() + MAX_TOOL_DETAIL_BYTES + "…".len()
        );
    }
}
