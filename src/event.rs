//! jcode NDJSON event model and the per-turn fold that drives the UI stream.
//!
//! ADR-0011: the only Provider is `jcode run --ndjson`, so this module owns the
//! whole wire vocabulary. Deserialization is deliberately permissive — every
//! field is optional and unknown fields/`type`s are ignored — because jcode
//! grows events between patch releases and a new one must never abort a turn.
//!
//! The fold lives in [`TurnAccumulator`] rather than inside the subprocess
//! reader so `text_replace` semantics are unit-testable without a child
//! process.

use serde::Deserialize;
use serde_json::Value;

use crate::types::VisibilityCategory;

/// Accumulated turn text cap. jcode can loop on a runaway generation; a turn
/// past this size is rejected instead of silently clipped, because a clipped
/// "authoritative" turn text would be indistinguishable from a complete one.
pub const MAX_TEXT_BYTES: usize = 512 * 1024;

/// A tool can dump a whole file into `tool_done.output`. The turn text cap does
/// not apply to tool chunks (they are not part of the turn text), so bound the
/// rendered detail here to keep one event from flooding the webview.
const MAX_TOOL_DETAIL_BYTES: usize = 2 * 1024;

/// Stop reasons that mean "the model finished normally".
const NORMAL_STOP_REASONS: [&str; 4] = ["stop", "end_turn", "stop_sequence", "completed"];

/// One unit of progress for the UI, in emission order.
///
/// A run emits at most one [`StreamChunk::Session`], any number of
/// [`StreamChunk::Delta`]s, and exactly one terminal
/// [`StreamChunk::Done`]/[`StreamChunk::Error`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamChunk {
    /// jcode's own session id, as soon as it is known (`Session::native_ref`).
    Session(String),
    /// Streamed output for one visibility category.
    Delta {
        /// Category the text belongs to.
        category: VisibilityCategory,
        /// Text as jcode produced it, never empty.
        text: String,
    },
    /// Authoritative full turn text.
    Done(String),
    /// Terminal failure for the turn.
    Error(String),
}

/// One NDJSON line from `jcode run --ndjson`.
///
/// Every field is optional and unknown fields are ignored: a jcode upgrade that
/// adds fields or event types must not break parsing.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct JcodeEvent {
    /// Event discriminator (`text_delta`, `done`, …).
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// Full text for `text_replace`/`done`, and the preferred body of a delta.
    pub text: Option<String>,
    /// Incremental body, used when `text` is absent.
    pub delta: Option<String>,
    /// Failure message on an `error` event.
    pub message: Option<String>,
    /// jcode session id, carried by `start`, `done` and `error`.
    pub session_id: Option<String>,
    /// Why the message ended, on `message_end`.
    pub stop_reason: Option<String>,
    /// Tool name on `tool_start`/`tool_done`.
    pub name: Option<String>,
    /// Tool result on `tool_done`; any JSON shape.
    pub output: Option<Value>,
    /// Tool failure on `tool_done`; any JSON shape.
    pub error: Option<Value>,
}

/// Map one event to the chunk it contributes, ignoring turn state.
///
/// Stateless: `text_replace` is reported as ordinary user output here, while
/// [`TurnAccumulator::push`] additionally rewrites the message it supersedes.
/// Returns `None` for boundary events (`message_end`, `connection_*`), for an
/// event whose payload is empty, and for an unknown `type`.
#[must_use]
pub fn classify(event: &JcodeEvent) -> Option<StreamChunk> {
    match event.kind.as_deref()? {
        "start" => Some(StreamChunk::Session(non_empty(
            event.session_id.as_deref()?,
        )?)),
        "text_delta" => delta(VisibilityCategory::UserOutput, delta_body(event)?),
        "text_replace" => delta(VisibilityCategory::UserOutput, event.text.as_deref()?),
        "reasoning_delta" => delta(VisibilityCategory::Thought, delta_body(event)?),
        "tool_start" | "tool_exec" => delta(VisibilityCategory::ToolCall, event.name.as_deref()?),
        "tool_input" => delta(VisibilityCategory::ToolCall, event.delta.as_deref()?),
        "tool_done" => delta(VisibilityCategory::ToolCall, &render_tool_done(event)),
        "done" => Some(StreamChunk::Done(event.text.clone().unwrap_or_default())),
        "error" => Some(StreamChunk::Error(error_message(event))),
        _ => None,
    }
}

/// Fold of one turn's events into the turn's text.
///
/// Models jcode's `text_replace` contract: a replace supersedes the message
/// being streamed, and a replace *after* `message_end` rewrites that finished
/// message instead of opening a new one (jcode does this when it recovers a
/// text-wrapped tool call). Without the distinction the turn text would be the
/// empty message that the replace appeared to start.
#[derive(Debug, Default)]
pub struct TurnAccumulator {
    /// Message currently being streamed.
    current: String,
    /// Whether `current` has been opened since the last `message_end`.
    current_started: bool,
    /// Last message closed by `message_end`.
    last: Option<String>,
    /// `stop_reason` of that last message.
    last_stop_reason: Option<String>,
    /// Text of the `done` event, once seen.
    done: Option<String>,
    /// Set once the turn failed; later events contribute nothing.
    failed: bool,
}

impl TurnAccumulator {
    /// A fold with no events applied.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one event and return the chunk it contributes, if any.
    ///
    /// Returns `Some(StreamChunk::Done)`/`Some(StreamChunk::Error)` exactly
    /// once; after a terminal chunk every further event returns `None`.
    /// `Session` is not emitted here — the driver tracks `session_id` across all
    /// event types, since `done` and `error` carry it too.
    pub fn push(&mut self, event: &JcodeEvent) -> Option<StreamChunk> {
        if self.failed || self.done.is_some() {
            return None;
        }
        match event.kind.as_deref()? {
            "text_delta" => {
                let text = delta_body(event)?;
                // An empty delta after `message_end` must not reopen the
                // current message: `done` would then prefer the empty current
                // text over the finished one.
                if text.is_empty() {
                    return None;
                }
                self.current_started = true;
                self.last_stop_reason = None;
                if !append_capped(&mut self.current, text) {
                    return Some(self.fail(overrun("the assistant response")));
                }
                delta(VisibilityCategory::UserOutput, text)
            }
            "text_replace" => {
                let text = event.text.as_deref()?;
                let accepted = if self.current_started || self.last.is_none() {
                    self.current_started = true;
                    self.current.clear();
                    append_capped(&mut self.current, text)
                } else {
                    let target = self.last.as_mut()?;
                    target.clear();
                    append_capped(target, text)
                };
                if !accepted {
                    return Some(self.fail(overrun("the replacement response")));
                }
                delta(VisibilityCategory::UserOutput, text)
            }
            "message_end" => {
                self.last = Some(std::mem::take(&mut self.current));
                self.current_started = false;
                self.last_stop_reason.clone_from(&event.stop_reason);
                None
            }
            "done" => Some(self.finalize(event)),
            "error" => Some(self.fail(error_message(event))),
            "reasoning_delta" | "tool_start" | "tool_input" | "tool_exec" | "tool_done" => {
                classify(event)
            }
            _ => None,
        }
    }

    /// The turn's text once the stream ended, or `None` when the turn failed or
    /// produced nothing.
    #[must_use]
    pub fn finish(self) -> Option<String> {
        if self.failed {
            return None;
        }
        if let Some(done) = self.done {
            return Some(done);
        }
        let text = if self.current_started {
            self.current
        } else {
            self.last.unwrap_or(self.current)
        };
        if text.is_empty() { None } else { Some(text) }
    }

    /// Resolve the authoritative turn text from a `done` event.
    ///
    /// `done.text` wins: jcode assembles it from the same messages and already
    /// accounts for replaces and tool turns. The accumulated messages are the
    /// fallback for a `done` that carries no text.
    fn finalize(&mut self, event: &JcodeEvent) -> StreamChunk {
        let text = event
            .text
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .or_else(|| {
                if self.current_started {
                    Some(self.current.clone())
                } else {
                    self.last.clone()
                }
            })
            .unwrap_or_default();
        if text.len() > MAX_TEXT_BYTES {
            return self.fail(overrun("the terminal response"));
        }
        if text.is_empty() {
            // A silent empty turn is indistinguishable from a broken one, so
            // surface the abnormal stop (`max_tokens`, a filter, …) instead.
            if let Some(reason) = self
                .last_stop_reason
                .as_deref()
                .filter(|reason| !is_normal_stop(reason))
            {
                return self.fail(format!(
                    "the jcode turn produced no text and stopped with {reason}"
                ));
            }
        }
        self.done = Some(text.clone());
        StreamChunk::Done(text)
    }

    /// Mark the turn failed and render its terminal chunk.
    fn fail(&mut self, message: String) -> StreamChunk {
        self.failed = true;
        StreamChunk::Error(cap_text(message))
    }
}

/// Build a non-empty delta chunk; an empty body contributes nothing.
fn delta(category: VisibilityCategory, text: &str) -> Option<StreamChunk> {
    if text.is_empty() {
        return None;
    }
    Some(StreamChunk::Delta {
        category,
        text: text.to_string(),
    })
}

/// `text` first, then `delta`: jcode uses either for the same payload.
fn delta_body(event: &JcodeEvent) -> Option<&str> {
    event.text.as_deref().or(event.delta.as_deref())
}

fn non_empty(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    Some(text.to_string())
}

fn is_normal_stop(reason: &str) -> bool {
    NORMAL_STOP_REASONS
        .iter()
        .any(|normal| reason.eq_ignore_ascii_case(normal))
}

fn overrun(subject: &str) -> String {
    format!("{subject} exceeded the {MAX_TEXT_BYTES}-byte limit")
}

/// Human message for an `error` event, falling back to its `error` payload.
fn error_message(event: &JcodeEvent) -> String {
    event
        .message
        .as_deref()
        .map(str::to_string)
        .or_else(|| event.error.as_ref().map(render_value))
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "jcode reported an unspecified error".to_string())
}

/// One readable line for a finished tool call: `name` alone, or
/// `name: <error|output>`. The error wins so a failure is never hidden behind
/// a successful-looking output field.
fn render_tool_done(event: &JcodeEvent) -> String {
    let name = event.name.as_deref().unwrap_or("tool");
    let detail = event
        .error
        .as_ref()
        .map(render_value)
        .filter(|detail| !detail.is_empty())
        .or_else(|| {
            event
                .output
                .as_ref()
                .map(render_value)
                .filter(|detail| !detail.is_empty())
        });
    match detail {
        Some(detail) => format!("{name}: {}", one_line(&detail)),
        None => name.to_string(),
    }
}

/// A JSON payload as text: a string verbatim, `null` as empty, anything else
/// as compact JSON.
fn render_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Flatten to a single bounded line for the one-line tool rendering.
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

/// Append within [`MAX_TEXT_BYTES`] only when the complete text fits.
///
/// Returns `false` when the text did not fit; the caller turns that into an
/// error rather than accepting the clipped result.
fn append_capped(destination: &mut String, text: &str) -> bool {
    if destination.len() >= MAX_TEXT_BYTES {
        return false;
    }
    let remaining = MAX_TEXT_BYTES - destination.len();
    if text.len() > remaining {
        return false;
    }
    destination.push_str(text);
    true
}

/// Clip a diagnostic message to [`MAX_TEXT_BYTES`] on a char boundary.
fn cap_text(mut text: String) -> String {
    let mut end = MAX_TEXT_BYTES.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Replay NDJSON lines exactly as the subprocess reader does: skip a line
    /// that is not a JSON object, fold the rest.
    fn replay(lines: &[&str]) -> (Vec<StreamChunk>, TurnAccumulator) {
        let mut accumulator = TurnAccumulator::new();
        let mut chunks = Vec::new();
        for line in lines {
            let Ok(event) = serde_json::from_str::<JcodeEvent>(line) else {
                continue;
            };
            if let Some(chunk) = accumulator.push(&event) {
                chunks.push(chunk);
            }
        }
        (chunks, accumulator)
    }

    fn user_output(text: &str) -> StreamChunk {
        StreamChunk::Delta {
            category: VisibilityCategory::UserOutput,
            text: text.to_string(),
        }
    }

    #[test]
    fn deltas_accumulate_into_the_turn_text() {
        let (chunks, accumulator) = replay(&[
            r#"{"type":"start","session_id":"s1","model":"m"}"#,
            r#"{"type":"text_delta","text":"Hel"}"#,
            r#"{"type":"text_delta","delta":"lo"}"#,
            r#"{"type":"message_end","stop_reason":"stop"}"#,
        ]);
        assert_eq!(chunks, vec![user_output("Hel"), user_output("lo")]);
        assert_eq!(accumulator.finish().as_deref(), Some("Hello"));
    }

    #[test]
    fn text_replace_supersedes_the_streaming_message() {
        let (_, accumulator) = replay(&[
            r#"{"type":"text_delta","text":"draft"}"#,
            r#"{"type":"text_replace","text":"final"}"#,
        ]);
        assert_eq!(accumulator.finish().as_deref(), Some("final"));
    }

    /// jcode replaces after `message_end` when it recovers a text-wrapped tool
    /// call; the replace must rewrite that message, not open an empty new one.
    #[test]
    fn text_replace_after_message_end_rewrites_the_finished_message() {
        let (_, accumulator) = replay(&[
            r#"{"type":"text_delta","text":"<tool>call</tool>"}"#,
            r#"{"type":"message_end","stop_reason":"stop"}"#,
            r#"{"type":"text_replace","text":"cleaned up"}"#,
        ]);
        assert_eq!(accumulator.finish().as_deref(), Some("cleaned up"));
    }

    #[test]
    fn done_text_is_the_authoritative_turn_text() {
        let (chunks, accumulator) = replay(&[
            r#"{"type":"text_delta","text":"partial"}"#,
            r#"{"type":"message_end","stop_reason":"stop"}"#,
            r#"{"type":"done","text":"whole turn","session_id":"s1"}"#,
        ]);
        assert_eq!(chunks.last(), Some(&StreamChunk::Done("whole turn".into())));
        assert_eq!(accumulator.finish().as_deref(), Some("whole turn"));
    }

    #[test]
    fn a_done_without_text_falls_back_to_the_accumulated_message() {
        let (chunks, _) = replay(&[
            r#"{"type":"text_delta","text":"only source"}"#,
            r#"{"type":"message_end","stop_reason":"stop"}"#,
            r#"{"type":"done"}"#,
        ]);
        assert_eq!(
            chunks.last(),
            Some(&StreamChunk::Done("only source".into()))
        );
    }

    #[test]
    fn an_empty_turn_that_stopped_abnormally_fails_instead_of_going_silent() {
        let (chunks, accumulator) = replay(&[
            r#"{"type":"message_end","stop_reason":"max_tokens"}"#,
            r#"{"type":"done"}"#,
        ]);
        let StreamChunk::Error(message) = chunks.last().unwrap() else {
            panic!("expected a terminal error, got {chunks:?}");
        };
        assert!(message.contains("max_tokens"), "got {message}");
        assert_eq!(accumulator.finish(), None);
    }

    #[test]
    fn an_over_cap_response_is_rejected_not_clipped() {
        let huge = "x".repeat(MAX_TEXT_BYTES + 1);
        let line = serde_json::json!({"type": "text_delta", "text": huge}).to_string();
        let (chunks, accumulator) = replay(&[&line]);
        let StreamChunk::Error(message) = chunks.last().unwrap() else {
            panic!("expected a terminal error, got {chunks:?}");
        };
        assert!(
            message.contains(&MAX_TEXT_BYTES.to_string()),
            "the error must name the limit, got {message}"
        );
        // Never a Done carrying clipped text.
        assert_eq!(accumulator.finish(), None);
    }

    /// The cap must not split a multi-byte character even while rejecting.
    #[test]
    fn an_over_cap_multibyte_response_is_rejected_without_panicking() {
        let huge = "あ".repeat(MAX_TEXT_BYTES);
        let line = serde_json::json!({"type": "text_delta", "text": huge}).to_string();
        let (chunks, _) = replay(&[&line]);
        assert!(matches!(chunks.last(), Some(StreamChunk::Error(_))));
    }

    #[test]
    fn a_non_json_line_is_skipped_and_an_unknown_event_is_ignored() {
        let (chunks, accumulator) = replay(&[
            "not json at all",
            r#"{"type":"connection_phase","phase":"handshake"}"#,
            r#"{"type":"brand_new_event_from_a_future_jcode","payload":{"a":1}}"#,
            r#"{"type":"text_delta","text":"survived"}"#,
        ]);
        assert_eq!(chunks, vec![user_output("survived")]);
        assert_eq!(accumulator.finish().as_deref(), Some("survived"));
    }

    #[test]
    fn reasoning_and_tool_events_land_in_their_categories() {
        let (chunks, _) = replay(&[
            r#"{"type":"reasoning_delta","delta":"thinking"}"#,
            r#"{"type":"tool_start","id":"t1","name":"bash"}"#,
            r#"{"type":"tool_input","delta":"{\"cmd\":"}"#,
            r#"{"type":"tool_exec","name":"bash"}"#,
            r#"{"type":"tool_done","id":"t1","name":"bash","output":"ok\n"}"#,
        ]);
        let expected = vec![
            StreamChunk::Delta {
                category: VisibilityCategory::Thought,
                text: "thinking".into(),
            },
            StreamChunk::Delta {
                category: VisibilityCategory::ToolCall,
                text: "bash".into(),
            },
            StreamChunk::Delta {
                category: VisibilityCategory::ToolCall,
                text: "{\"cmd\":".into(),
            },
            StreamChunk::Delta {
                category: VisibilityCategory::ToolCall,
                text: "bash".into(),
            },
            StreamChunk::Delta {
                category: VisibilityCategory::ToolCall,
                text: "bash: ok".into(),
            },
        ];
        assert_eq!(chunks, expected);
    }

    #[test]
    fn a_failed_tool_reports_its_error_and_a_structured_output_is_json() {
        let failed = serde_json::from_str::<JcodeEvent>(
            r#"{"type":"tool_done","name":"write","output":"ignored","error":"denied"}"#,
        )
        .unwrap();
        assert_eq!(
            classify(&failed),
            Some(StreamChunk::Delta {
                category: VisibilityCategory::ToolCall,
                text: "write: denied".into(),
            })
        );
        let structured = serde_json::from_str::<JcodeEvent>(
            r#"{"type":"tool_done","name":"ls","output":{"n":1}}"#,
        )
        .unwrap();
        assert_eq!(
            classify(&structured),
            Some(StreamChunk::Delta {
                category: VisibilityCategory::ToolCall,
                text: r#"ls: {"n":1}"#.into(),
            })
        );
        let bare =
            serde_json::from_str::<JcodeEvent>(r#"{"type":"tool_done","name":"ls","output":null}"#)
                .unwrap();
        assert_eq!(
            classify(&bare),
            Some(StreamChunk::Delta {
                category: VisibilityCategory::ToolCall,
                text: "ls".into(),
            })
        );
    }

    #[test]
    fn an_error_event_is_terminal_and_keeps_its_message() {
        let (chunks, accumulator) = replay(&[
            r#"{"type":"text_delta","text":"before"}"#,
            r#"{"type":"error","message":"provider refused","session_id":"s1"}"#,
            r#"{"type":"text_delta","text":"after"}"#,
        ]);
        assert_eq!(
            chunks,
            vec![
                user_output("before"),
                StreamChunk::Error("provider refused".into()),
            ]
        );
        assert_eq!(accumulator.finish(), None);
    }

    #[test]
    fn a_start_event_classifies_as_the_session_id_but_never_as_a_delta() {
        let start =
            serde_json::from_str::<JcodeEvent>(r#"{"type":"start","session_id":"abc"}"#).unwrap();
        assert_eq!(classify(&start), Some(StreamChunk::Session("abc".into())));
        assert_eq!(TurnAccumulator::new().push(&start), None);
    }

    #[test]
    fn an_empty_delta_after_message_end_does_not_reopen_the_message() {
        let (_, accumulator) = replay(&[
            r#"{"type":"text_delta","text":"kept"}"#,
            r#"{"type":"message_end","stop_reason":"stop"}"#,
            r#"{"type":"text_delta","text":""}"#,
        ]);
        assert_eq!(accumulator.finish().as_deref(), Some("kept"));
    }
}
