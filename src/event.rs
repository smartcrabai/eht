//! Projection of SDK API events into EHT's stable UI stream contract.

pub(crate) mod digest;

use std::collections::HashMap;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use jcode_sdk::ApiEvent;
use serde_json::Value;

use crate::types::VisibilityCategory;

/// EHT's accumulated turn text limit, retained from the former NDJSON adapter.
pub const MAX_TEXT_BYTES: usize = 512 * 1024;
pub(crate) const MAX_TOOL_DETAIL_BYTES: usize = 2 * 1024;
const ANONYMOUS_MESSAGE: &str = "";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolState {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolBlock {
    pub call_id: String,
    pub name: String,
    pub input: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_argument: String,
    pub output: String,
    /// What a collapsed block shows of the whole output.
    #[serde(default)]
    pub digest: Box<digest::OutputDigest>,
    pub error: Option<String>,
    pub state: ToolState,
    #[serde(skip, default = "Instant::now")]
    pub(crate) started: Instant,
    pub elapsed_ms: Option<u64>,
}

impl ToolBlock {
    pub(crate) fn new(call_id: String, name: String) -> Self {
        Self {
            call_id,
            name,
            input: String::new(),
            display_argument: String::new(),
            output: String::new(),
            digest: Box::default(),
            error: None,
            state: ToolState::Running,
            started: Instant::now(),
            elapsed_ms: None,
        }
    }

    /// A finished call of an earlier run, whose duration is not known.
    pub(crate) fn restored(
        call_id: String,
        name: &str,
        input: &Value,
        output: &str,
        error: Option<&str>,
    ) -> Self {
        let mut block = Self::new(call_id, name.to_string());
        block.set_custom_input(input);
        block.append_output(output);
        block.finish(error);
        block.elapsed_ms = None;
        block
    }

    pub(crate) fn finish(&mut self, error: Option<&str>) {
        self.digest.finish(self.edits_files());
        self.error = error.map(bounded_detail);
        self.state = if self.error.is_some() {
            ToolState::Failed
        } else {
            ToolState::Done
        };
        self.elapsed_ms = Some(self.millis());
    }

    pub(crate) fn millis(&self) -> u64 {
        self.elapsed_ms.unwrap_or_else(|| {
            u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
        })
    }

    pub(crate) fn set_custom_input(&mut self, input: &Value) {
        self.input = bounded_detail(&input.to_string());
        self.display_argument = TOOL_ARGUMENT_KEYS
            .iter()
            .find_map(|key| input[*key].as_str())
            .map_or_else(String::new, bounded_detail);
    }

    pub(crate) fn edits_files(&self) -> bool {
        matches!(
            self.name.as_str(),
            "edit" | "multiedit" | "write" | "replace" | "patch" | "apply_patch"
        )
    }

    /// Lines of the file that a finished `read` returned. Results without line
    /// numbers, such as a PDF, count as they are.
    pub(crate) fn lines_read(&self) -> usize {
        match self.digest.numbered {
            0 if self.output.trim() == "(empty file)" => 0,
            0 => self.digest.total,
            numbered => numbered,
        }
    }

    pub(crate) fn append_output(&mut self, text: &str) {
        self.digest.push(text);
        append_bounded(&mut self.output, text, MAX_TOOL_DETAIL_BYTES);
    }
}

const TOOL_ARGUMENT_KEYS: [&str; 4] = ["command", "path", "file_path", "task"];

/// Finds the argument to display in a tool input that arrives in pieces. Each
/// byte is looked at once, because inputs can be large and pieces tiny.
#[derive(Debug, Default)]
struct ArgumentScanner {
    depth: usize,
    in_string: bool,
    escaped: bool,
    /// Whether a `:` came since the last `,` of the outer object.
    after_colon: bool,
    /// Which of [`TOOL_ARGUMENT_KEYS`] the value belongs to.
    key: Option<usize>,
    /// The outer key or wanted value being read, still escaped.
    raw: String,
    values: [Option<String>; TOOL_ARGUMENT_KEYS.len()],
}

impl ArgumentScanner {
    fn push(&mut self, delta: &str) {
        for c in delta.chars() {
            if self.in_string {
                if c == '"' && !self.escaped {
                    self.in_string = false;
                    self.close_string();
                    continue;
                }
                self.escaped = c == '\\' && !self.escaped;
                let wanted = self.depth == 1 && (!self.after_colon || self.key.is_some());
                if wanted && self.raw.len() < MAX_TEXT_BYTES {
                    self.raw.push(c);
                }
                continue;
            }
            match c {
                '"' => {
                    self.in_string = true;
                    self.raw.clear();
                }
                '{' | '[' => self.depth += 1,
                '}' | ']' => self.depth = self.depth.saturating_sub(1),
                ':' if self.depth == 1 => self.after_colon = true,
                ',' if self.depth == 1 => {
                    self.after_colon = false;
                    self.key = None;
                }
                _ => {}
            }
        }
    }

    fn close_string(&mut self) {
        if self.depth != 1 {
            return;
        }
        let text = serde_json::from_str::<String>(&format!("\"{}\"", self.raw)).ok();
        if !self.after_colon {
            self.key = TOOL_ARGUMENT_KEYS
                .iter()
                .position(|key| text.as_deref() == Some(key));
        } else if let Some(key) = self.key {
            self.values[key] = text.as_deref().map(bounded_detail);
        }
    }

    fn argument(&self) -> &str {
        self.values.iter().flatten().next().map_or("", |text| text)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read_input: Option<u64>,
    pub cache_creation_input: Option<u64>,
    pub effective_budget: Option<usize>,
}

/// One unit of progress for the UI, in emission order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamChunk {
    /// Streamed output for one visibility category.
    Delta {
        category: VisibilityCategory,
        text: String,
    },
    Tool(ToolBlock),
    Usage(TokenUsage),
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
    tools: HashMap<String, ToolBlock>,
    /// Scanners of the running tools' inputs by call id.
    arguments: HashMap<String, ArgumentScanner>,
    last_started: Option<String>,
    /// Requests to run a custom tool counted against the unfinished calls, by
    /// call id and tool name.
    served: HashMap<(String, String), usize>,
}

impl TurnAccumulator {
    /// Take the final non-blank assistant message after a successful `Done`.
    pub(crate) fn take_output(&mut self) -> Option<String> {
        self.messages
            .iter_mut()
            .rev()
            .find(|(_, text)| !text.trim().is_empty())
            .map(|(_, text)| std::mem::take(text))
    }

    /// Apply an SDK event and return its UI-facing contribution, if any.
    #[expect(
        clippy::too_many_lines,
        reason = "keeps the SDK event projection in one match"
    )]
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
            ApiEvent::ToolStart { call_id, name, .. } => {
                self.last_started = Some(call_id.clone());
                Some(StreamChunk::Tool(self.tool(call_id, name).clone()))
            }
            ApiEvent::ToolExec { call_id, name, .. } => {
                Some(StreamChunk::Tool(self.tool(call_id, name).clone()))
            }
            ApiEvent::ToolInputDelta { call_id, delta, .. } => {
                let call_id = if call_id.is_empty() {
                    self.last_started.clone()?
                } else {
                    call_id
                };
                let scanner = self.arguments.entry(call_id.clone()).or_default();
                scanner.push(&delta);
                let argument = scanner.argument().to_string();
                let tool = self.tool(call_id, String::new());
                append_bounded(&mut tool.input, &delta, MAX_TOOL_DETAIL_BYTES);
                // Only the argument is displayed, and most pieces leave it be.
                let changed = tool.display_argument != argument;
                tool.display_argument = argument;
                (changed && !tool.name.is_empty()).then(|| StreamChunk::Tool(tool.clone()))
            }
            ApiEvent::ToolOutputDelta { call_id, delta, .. } => {
                let tool = self.tool(call_id, String::new());
                tool.append_output(&delta);
                (!tool.name.is_empty()).then(|| StreamChunk::Tool(tool.clone()))
            }
            ApiEvent::ToolDone {
                call_id,
                name,
                output,
                error,
                ..
            } => {
                self.arguments.remove(&call_id);
                // A later message of the model can use the id again.
                self.served.retain(|(served, _), _| *served != call_id);
                let mut tool = self
                    .tools
                    .remove(&call_id)
                    .unwrap_or_else(|| ToolBlock::new(call_id, name.clone()));
                tool.name = name;
                tool.append_output(&output);
                tool.finish(error.as_deref());
                Some(StreamChunk::Tool(tool))
            }
            ApiEvent::TokenUsage {
                input,
                output,
                cache_read_input,
                cache_creation_input,
                effective_budget,
                ..
            } => Some(StreamChunk::Usage(TokenUsage {
                input,
                output,
                cache_read_input,
                cache_creation_input,
                effective_budget,
            })),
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

    /// The card that jcode's events so far give the call of the custom tool
    /// `name` that it asks `eht` to run: `Some(Some(id))` for a card under that
    /// id, `Some(None)` when they give it none, and `None` when they do not
    /// show the call yet. An answer counts the request against that call.
    ///
    /// Those events carry the model's call id, not the one of the request to
    /// run the tool, and jcode can send the request ahead of them, also ahead
    /// of the `ToolDone` of the call before. jcode runs the model's calls one
    /// at a time in their order, so the one it runs is the oldest that can
    /// still ask for this tool: a call of the tool once, `batch` as often as it
    /// lists the tool. `batch` sends no events about the calls it makes.
    #[expect(
        clippy::option_option,
        reason = "not shown yet and shown without a card are different answers"
    )]
    pub(crate) fn claim_custom_call(&mut self, name: &str) -> Option<Option<String>> {
        let (call_id, batched) = self
            .tools
            .values()
            .filter(|tool| {
                let served = self.served.get(&(tool.call_id.clone(), name.to_string()));
                served.copied().unwrap_or(0) < requests_of(tool, name)
            })
            .min_by_key(|tool| tool.started)
            .map(|tool| (tool.call_id.clone(), tool.name == "batch"))?;
        *self
            .served
            .entry((call_id.clone(), name.to_string()))
            .or_default() += 1;
        Some((!batched).then_some(call_id))
    }

    fn tool(&mut self, call_id: String, name: String) -> &mut ToolBlock {
        let tool = self
            .tools
            .entry(call_id.clone())
            .or_insert_with(|| ToolBlock::new(call_id, String::new()));
        if !name.is_empty() {
            tool.name = name;
        }
        tool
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

/// How many requests to run `name` the model's call `tool` can cause.
fn requests_of(tool: &ToolBlock, name: &str) -> usize {
    if tool.name == name {
        return 1;
    }
    if tool.name != "batch" {
        return 0;
    }
    // jcode takes `name` for `tool` in an entry.
    match serde_json::from_str::<Value>(&tool.input) {
        Ok(input) => input["tool_calls"].as_array().map_or(0, |calls| {
            calls
                .iter()
                .filter(|call| call["tool"] == name || call["name"] == name)
                .count()
        }),
        // Not all of it has arrived, or only its start is kept.
        Err(_) => usize::MAX,
    }
}

fn delta(category: VisibilityCategory, text: String) -> StreamChunk {
    StreamChunk::Delta { category, text }
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn bounded_detail(text: &str) -> String {
    let mut output = String::new();
    append_bounded(&mut output, text, MAX_TOOL_DETAIL_BYTES);
    output
}

fn append_bounded(output: &mut String, text: &str, limit: usize) {
    if output.len() > limit {
        return;
    }
    let available = limit - output.len();
    if text.len() <= available {
        output.push_str(text);
    } else {
        output.push_str(&text[..text.floor_char_boundary(available)]);
        output.push('…');
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn tool_arguments_respect_json_boundaries_and_key_precedence() {
        for (input, expected) in [
            (
                r#"{"metadata":{"command":"ignored"},"path":"a\u0020b","task":"unfinished"#,
                "a b",
            ),
            (
                r#"{"file_path":"other","path":"local","command":"pwd""#,
                "pwd",
            ),
            (
                r#"{"content":"\"path\":\"no\"\\","n":[1,{"path":"no"}],"path":"say \"日本\"""#,
                "say \"日本\"",
            ),
            (r#"{"task": 1, "path""#, ""),
        ] {
            let mut whole = ArgumentScanner::default();
            whole.push(input);
            assert_eq!(whole.argument(), expected);
            let mut pieces = ArgumentScanner::default();
            for c in input.chars() {
                pieces.push(c.encode_utf8(&mut [0; 4]));
            }
            assert_eq!(pieces.argument(), expected, "one character at a time");
        }
        let mut custom = ToolBlock::new("custom".into(), "eht_subagent".into());
        custom.set_custom_input(&serde_json::json!({"task": "review the plan"}));
        custom.finish(None);
        assert_eq!(custom.display_argument, "review the plan");
    }

    #[test]
    fn output_pane_uses_the_last_nonblank_message_after_replacements() {
        let mut turn = TurnAccumulator::default();
        for (id, text) in [("a", "first"), ("b", "draft"), ("c", "discard")] {
            turn.push(ApiEvent::TextDelta {
                session_id: "s".into(),
                message_id: Some(id.into()),
                text: text.into(),
            });
        }
        for (id, text) in [("b", "final"), ("c", ""), ("d", " \n")] {
            turn.push(ApiEvent::TextReplace {
                session_id: "s".into(),
                message_id: Some(id.into()),
                text: text.into(),
            });
        }
        assert_eq!(
            turn.push(ApiEvent::TurnDone {
                session_id: "s".into(),
                success: None,
                stop_reason: None,
                pending_soft_interrupts: None,
            }),
            Some(StreamChunk::Done("firstfinal \n".into()))
        );
        assert_eq!(turn.take_output().as_deref(), Some("final"));
    }

    #[test]
    fn output_pane_has_no_reply_after_the_only_text_is_replaced_with_empty() {
        let mut turn = TurnAccumulator::default();
        turn.push(ApiEvent::TextDelta {
            session_id: "s".into(),
            message_id: Some("m".into()),
            text: "draft".into(),
        });
        turn.push(ApiEvent::TextReplace {
            session_id: "s".into(),
            message_id: Some("m".into()),
            text: String::new(),
        });
        assert_eq!(
            turn.push(ApiEvent::TurnDone {
                session_id: "s".into(),
                success: Some(true),
                stop_reason: None,
                pending_soft_interrupts: None,
            }),
            Some(StreamChunk::Done(String::new()))
        );
        assert_eq!(turn.take_output(), None);
    }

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
    fn a_large_streamed_input_costs_no_more_than_its_size() {
        let mut turn = TurnAccumulator::default();
        turn.push(ApiEvent::ToolStart {
            session_id: "s".into(),
            call_id: "write".into(),
            name: "write".into(),
        });
        let content = "some file text\\n".repeat(16 * 1024);
        let input = format!(r#"{{"path":"notes.txt","content":"{content}"}}"#);
        let begin = Instant::now();
        let mut emitted = 0;
        let mut shown = Vec::new();
        for delta in input.as_bytes().chunks(16) {
            let chunk = turn.push(ApiEvent::ToolInputDelta {
                session_id: "s".into(),
                call_id: "write".into(),
                delta: String::from_utf8(delta.to_vec()).unwrap(),
            });
            if let Some(StreamChunk::Tool(tool)) = chunk {
                emitted += serde_json::to_string(&tool).unwrap().len();
                shown.push(tool.display_argument);
            }
            assert!(emitted < input.len(), "emitted {emitted} bytes so far");
            assert!(begin.elapsed().as_secs() < 5, "took too long");
        }
        assert_eq!(shown, ["notes.txt"]);
    }

    #[test]
    fn tool_result_details_are_bounded() {
        let long = "x".repeat(MAX_TOOL_DETAIL_BYTES + 1);
        assert_eq!(
            bounded_detail(&long).len(),
            MAX_TOOL_DETAIL_BYTES + "…".len()
        );
    }
}
