//! EHT's model-facing session tools, executed by the SDK event worker.
//!
//! This module owns `eht_html` and `eht_question`; `eht_plan` lives in
//! [`crate::plan_mode`]. Tool schemas remain compatible with the existing
//! TypeScript contract, and every handler validates model-provided input.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::domain::grid::validate_grid;
use crate::types::{ContentType, GridBlock, as_finite_integral};

/// jcode tools that no session of EHT gets. `schedule` leaves tasks in the
/// daemon that run later without a budget; `/loop` is EHT's bounded way to
/// repeat work (ADR-0031).
pub const BLOCKED_TOOLS: [&str; 1] = ["schedule"];

/// jcode tools that a turn `/loop` sends, and what it causes, do not get either:
/// the usage of the agents `swarm` starts never reaches EHT, so the loop's token
/// budget could not hold them.
const LOOP_BLOCKED_TOOLS: [&str; 1] = ["swarm"];

/// What to disable in a turn or a child session.
pub(crate) fn blocked(of_loop: bool) -> Vec<&'static str> {
    let of_loop = of_loop.then_some(LOOP_BLOCKED_TOOLS).into_iter().flatten();
    BLOCKED_TOOLS.into_iter().chain(of_loop).collect()
}

/// A tool implementation: model-supplied JSON in, JSON result or an error
/// message out. `Arc` shares a handler with one session's SDK event worker.
pub type ToolHandler = Arc<dyn Fn(Value) -> Result<Value, String> + Send + Sync>;

/// One model-facing custom tool definition and its application handler.
pub struct EhtTool {
    /// Bare tool name, e.g. `eht_html`.
    pub name: String,
    /// Model-facing description.
    pub description: String,
    /// JSON Schema for the tool input.
    pub input_schema: Value,
    /// Implementation invoked with the raw model payload.
    pub handler: ToolHandler,
}

/// Name of the grid-rendering tool.
pub const EHT_HTML_TOOL: &str = "eht_html";
/// Name of the ask-the-user tool.
pub const EHT_QUESTION_TOOL: &str = "eht_question";

/// `contentType` enum, in the order the JSON Schema lists it.
const GRID_CONTENT_TYPES: [&str; 4] = ["html", "markdown", "text", "image"];

/// A question presented to the user by [`question_tool`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// The question text.
    pub question: String,
    /// Optional preset answers offered to the user.
    pub options: Option<Vec<String>>,
}

/// 0-indexed coordinate: a JSON number that is a non-negative integer fitting
/// `u32`. `GridBlock` stores coordinates as `u32`, so out-of-range values must
/// be rejected here — `validate_grid` can no longer see them.
fn as_coord(value: &Value) -> Option<u32> {
    as_finite_integral(value).and_then(|n| u32::try_from(n).ok())
}

/// Span: like a coordinate, but `>= 1`.
fn as_span(value: &Value) -> Option<u32> {
    as_coord(value).filter(|n| *n >= 1)
}

fn as_content_type(name: &str) -> Option<ContentType> {
    match name {
        "html" => Some(ContentType::Html),
        "markdown" => Some(ContentType::Markdown),
        "text" => Some(ContentType::Text),
        "image" => Some(ContentType::Image),
        _ => None,
    }
}

/// Validate an `eht_html` payload and narrow it to grid blocks.
///
/// Shape errors (missing object, missing/mistyped fields) fail fast, exactly as
/// the TypeScript `asBlocks` guard did. Value errors (out-of-range coordinates,
/// spans `< 1`, unknown `contentType`) are accumulated per block with the same
/// `block <i>: <message>` prefix `validate_grid` uses, then reported together.
/// Overlap and empty-content checks stay in the domain validator, and only run
/// once every block parsed — overlap is meaningless with unusable coordinates.
pub(crate) fn as_blocks(input: &Value) -> Result<Vec<GridBlock>, String> {
    let raw_blocks = input
        .as_object()
        .and_then(|object| object.get("blocks"))
        .and_then(Value::as_array)
        .ok_or_else(|| "eht_html: input must be an object with a `blocks` array".to_string())?;

    let mut blocks = Vec::with_capacity(raw_blocks.len());
    let mut errors: Vec<String> = Vec::new();

    for (i, raw) in raw_blocks.iter().enumerate() {
        let fields = raw
            .as_object()
            .ok_or_else(|| format!("eht_html: blocks[{i}] must be an object"))?;
        let number = |key: &str| fields.get(key).filter(|value| value.is_number());
        let (
            Some(row),
            Some(col),
            Some(col_span),
            Some(row_span),
            Some(content_type),
            Some(content),
        ) = (
            number("row"),
            number("col"),
            number("colSpan"),
            number("rowSpan"),
            fields.get("contentType").and_then(Value::as_str),
            fields.get("content").and_then(Value::as_str),
        )
        else {
            return Err(format!(
                "eht_html: blocks[{i}] missing/invalid required fields"
            ));
        };

        let row = as_coord(row);
        if row.is_none() {
            errors.push(format!(
                "block {i}: row must be a non-negative integer (0-indexed, top-left origin)"
            ));
        }
        let col = as_coord(col);
        if col.is_none() {
            errors.push(format!(
                "block {i}: col must be a non-negative integer (0-indexed, top-left origin)"
            ));
        }
        let row_span = as_span(row_span);
        if row_span.is_none() {
            errors.push(format!("block {i}: rowSpan must be an integer >= 1"));
        }
        let col_span = as_span(col_span);
        if col_span.is_none() {
            errors.push(format!("block {i}: colSpan must be an integer >= 1"));
        }
        let content_type = as_content_type(content_type);
        if content_type.is_none() {
            errors.push(format!(
                "block {i}: contentType must be one of: html, markdown, text, image"
            ));
        }

        if let (Some(row), Some(col), Some(col_span), Some(row_span), Some(content_type)) =
            (row, col, col_span, row_span, content_type)
        {
            blocks.push(GridBlock {
                row,
                col,
                col_span,
                row_span,
                content_type,
                content: content.to_string(),
            });
        }
    }

    if errors.is_empty() {
        errors = validate_grid(&blocks);
    }
    if errors.is_empty() {
        Ok(blocks)
    } else {
        Err(format!("eht_html: {}", errors.join("; ")))
    }
}

/// Validate an `eht_question` payload and narrow it to a [`Question`].
fn as_question(input: &Value) -> Result<Question, String> {
    let fields = input.as_object().ok_or_else(|| {
        "eht_question: input must be an object with a string `question`".to_string()
    })?;
    let question = fields
        .get("question")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "eht_question: input must be an object with a string `question`".to_string()
        })?
        .to_string();

    // An absent `options` means "free-form answer"; anything present must be a
    // string array, so `null` is rejected just as the TypeScript guard did.
    let options = match fields.get("options") {
        None => None,
        Some(value) => {
            let items = value
                .as_array()
                .ok_or_else(|| "eht_question: `options` must be an array of strings".to_string())?;
            let mut options = Vec::with_capacity(items.len());
            for item in items {
                let option = item.as_str().ok_or_else(|| {
                    "eht_question: `options` must be an array of strings".to_string()
                })?;
                options.push(option.to_string());
            }
            Some(options)
        }
    };

    Ok(Question { question, options })
}

/// CONTEXT.md Grid Block: `eht_html` renders a layout grid into EHT's preview.
///
/// `render` is called with the validated blocks and must not block — it only
/// hands the blocks to the UI event sink.
#[must_use]
pub fn html_tool(render: impl Fn(Vec<GridBlock>) + Send + Sync + 'static) -> EhtTool {
    EhtTool {
        name: EHT_HTML_TOOL.to_string(),
        description: "Render content blocks into the EHT preview as a grid layout. Input is a \
                      `blocks` array; each block has 0-indexed row/col origin, colSpan, rowSpan, \
                      contentType (html, markdown, text, image) and content."
            .to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "blocks": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["row", "col", "colSpan", "rowSpan", "contentType", "content"],
                        "properties": {
                            "row": { "type": "number", "description": "0-indexed top-left row" },
                            "col": { "type": "number", "description": "0-indexed top-left column" },
                            "colSpan": { "type": "number", "description": "columns spanned" },
                            "rowSpan": { "type": "number", "description": "rows spanned" },
                            "contentType": { "type": "string", "enum": GRID_CONTENT_TYPES },
                            "content": { "type": "string" }
                        }
                    }
                }
            },
            "required": ["blocks"]
        }),
        handler: Arc::new(move |input| {
            let blocks = as_blocks(&input)?;
            let rendered = blocks.len();
            render(blocks);
            Ok(json!({ "ok": true, "rendered": rendered }))
        }),
    }
}

/// `eht_question` asks the user something and returns their answer.
///
/// ADR-0007: **this parks the calling thread until the user replies, which may
/// take minutes.** `ask` is expected to publish a `tool.question` event and
/// block on the answer channel, so the handler must only ever be invoked from a
/// per-request bridge thread — never from an executor that other work shares.
#[must_use]
pub fn question_tool(
    ask: impl Fn(Question) -> Result<String, String> + Send + Sync + 'static,
) -> EhtTool {
    EhtTool {
        name: EHT_QUESTION_TOOL.to_string(),
        description: "Ask the user a question and return their answer. Blocks until the user \
                      replies, which may take minutes."
            .to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "question": { "type": "string" },
                "options": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["question"]
        }),
        handler: Arc::new(move |input| {
            let question = as_question(&input)?;
            Ok(Value::String(ask(question)?))
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Mutex;

    use super::*;

    fn block(row: u32, col: u32, row_span: u32, col_span: u32) -> Value {
        json!({
            "row": row,
            "col": col,
            "colSpan": col_span,
            "rowSpan": row_span,
            "contentType": "text",
            "content": "hi"
        })
    }

    /// The schema is the model's only contract; a drift here silently changes
    /// what the model sends. Compared against the pre-migration TypeScript
    /// contract.
    #[test]
    fn html_schema_matches_the_shipped_schema() {
        let expected: Value = serde_json::from_str(
            r#"{
              "type": "object",
              "properties": {
                "blocks": {
                  "type": "array",
                  "items": {
                    "type": "object",
                    "required": ["row", "col", "colSpan", "rowSpan", "contentType", "content"],
                    "properties": {
                      "row": { "type": "number", "description": "0-indexed top-left row" },
                      "col": { "type": "number", "description": "0-indexed top-left column" },
                      "colSpan": { "type": "number", "description": "columns spanned" },
                      "rowSpan": { "type": "number", "description": "rows spanned" },
                      "contentType": {
                        "type": "string",
                        "enum": ["html", "markdown", "text", "image"]
                      },
                      "content": { "type": "string" }
                    }
                  }
                }
              },
              "required": ["blocks"]
            }"#,
        )
        .unwrap();
        let tool = html_tool(|_| {});
        assert_eq!(tool.name, "eht_html");
        assert_eq!(tool.input_schema, expected);
        // Serialized form must keep `required`'s order — it is an array.
        assert!(
            serde_json::to_string(&tool.input_schema)
                .unwrap()
                .contains(r#"["row","col","colSpan","rowSpan","contentType","content"]"#)
        );
    }

    #[test]
    fn question_schema_matches_the_shipped_schema() {
        let expected: Value = serde_json::from_str(
            r#"{
              "type": "object",
              "properties": {
                "question": { "type": "string" },
                "options": { "type": "array", "items": { "type": "string" } }
              },
              "required": ["question"]
            }"#,
        )
        .unwrap();
        let tool = question_tool(|_| Ok(String::new()));
        assert_eq!(tool.name, "eht_question");
        assert_eq!(tool.input_schema, expected);
    }

    #[test]
    fn html_renders_validated_blocks() {
        let seen: Arc<Mutex<Vec<GridBlock>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let tool = html_tool(move |blocks| sink.lock().unwrap().extend(blocks));

        let out = (tool.handler)(json!({
            "blocks": [block(0, 0, 1, 2), block(1, 0, 1, 1)]
        }))
        .unwrap();

        assert_eq!(out, json!({ "ok": true, "rendered": 2 }));
        let blocks = seen.lock().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].col_span, 2);
        assert_eq!(blocks[0].content_type, ContentType::Text);
    }

    #[test]
    fn html_accepts_integral_decimal_grid_numbers() {
        let tool = html_tool(|_| {});
        let out = (tool.handler)(json!({
            "blocks": [{
                "row": 1.0,
                "col": 2.0,
                "colSpan": 3.0,
                "rowSpan": 1.0,
                "contentType": "text",
                "content": "decimal integers"
            }]
        }))
        .unwrap();
        assert_eq!(out, json!({ "ok": true, "rendered": 1 }));
    }

    #[test]
    fn html_rejects_bad_shapes_without_rendering() {
        let rendered = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&rendered);
        let tool = html_tool(move |_| *counter.lock().unwrap() += 1);
        let call = |input: Value| (tool.handler)(input).unwrap_err();

        for input in [json!({}), json!({ "blocks": {} }), json!([]), Value::Null] {
            assert_eq!(
                call(input),
                "eht_html: input must be an object with a `blocks` array"
            );
        }
        assert_eq!(
            call(json!({ "blocks": [1] })),
            "eht_html: blocks[0] must be an object"
        );
        assert_eq!(
            call(json!({ "blocks": [{ "row": 0 }] })),
            "eht_html: blocks[0] missing/invalid required fields"
        );
        // `contentType` present but not a string is a shape error, not a
        // membership error.
        assert_eq!(
            call(json!({ "blocks": [{
                "row": 0, "col": 0, "colSpan": 1, "rowSpan": 1,
                "contentType": 3, "content": "hi"
            }] })),
            "eht_html: blocks[0] missing/invalid required fields"
        );
        assert_eq!(*rendered.lock().unwrap(), 0);
    }

    #[test]
    fn html_rejects_bad_values_with_domain_wording() {
        let tool = html_tool(|_| {});
        let call = |input: Value| (tool.handler)(input).unwrap_err();

        assert_eq!(
            call(json!({ "blocks": [{
                "row": -1, "col": 1.5, "colSpan": 0, "rowSpan": -2,
                "contentType": "diagram", "content": "hi"
            }] })),
            "eht_html: block 0: row must be a non-negative integer (0-indexed, top-left origin); \
             block 0: col must be a non-negative integer (0-indexed, top-left origin); \
             block 0: rowSpan must be an integer >= 1; \
             block 0: colSpan must be an integer >= 1; \
             block 0: contentType must be one of: html, markdown, text, image"
        );
        assert!(
            call(json!({ "blocks": [{
            "row": 4_294_967_296.0, "col": 0, "colSpan": 1, "rowSpan": 1,
            "contentType": "text", "content": "too large"
        }] }))
            .contains("row must be a non-negative integer")
        );
    }

    /// Overlap and empty content are the domain validator's job; `eht_html`
    /// must surface them instead of rendering a broken grid.
    #[test]
    fn html_rejects_overlapping_blocks_via_domain_validator() {
        let tool = html_tool(|_| {});
        // Wording belongs to the domain validator; only the rejection and the
        // `eht_html: ` prefix are this module's contract.
        let err = (tool.handler)(json!({
            "blocks": [block(0, 0, 2, 2), block(1, 1, 1, 1)]
        }))
        .unwrap_err();
        assert!(err.starts_with("eht_html: "), "{err}");

        let err = (tool.handler)(json!({ "blocks": [{
            "row": 0, "col": 0, "colSpan": 1, "rowSpan": 1,
            "contentType": "text", "content": "   "
        }] }))
        .unwrap_err();
        assert!(err.starts_with("eht_html: "), "{err}");
    }

    #[test]
    fn question_passes_the_question_through_and_returns_the_answer() {
        let asked = Arc::new(Mutex::new(Vec::<Question>::new()));
        let log = Arc::clone(&asked);
        let tool = question_tool(move |q| {
            log.lock().unwrap().push(q);
            Ok("yes".to_string())
        });

        let out =
            (tool.handler)(json!({ "question": "ship it?", "options": ["yes", "no"] })).unwrap();
        assert_eq!(out, Value::String("yes".to_string()));

        let out = (tool.handler)(json!({ "question": "free form?" })).unwrap();
        assert_eq!(out, Value::String("yes".to_string()));

        let asked = asked.lock().unwrap();
        assert_eq!(
            asked[0],
            Question {
                question: "ship it?".to_string(),
                options: Some(vec!["yes".to_string(), "no".to_string()]),
            }
        );
        assert_eq!(asked[1].options, None);
    }

    #[test]
    fn question_rejects_bad_shapes_without_asking() {
        let asked = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&asked);
        let tool = question_tool(move |_| {
            *counter.lock().unwrap() += 1;
            Ok(String::new())
        });
        let call = |input: Value| (tool.handler)(input).unwrap_err();

        for input in [json!({}), json!({ "question": 1 }), json!([]), Value::Null] {
            assert_eq!(
                call(input),
                "eht_question: input must be an object with a string `question`"
            );
        }
        for input in [
            json!({ "question": "q", "options": "a" }),
            json!({ "question": "q", "options": ["a", 2] }),
            json!({ "question": "q", "options": null }),
        ] {
            assert_eq!(
                call(input),
                "eht_question: `options` must be an array of strings"
            );
        }
        assert_eq!(*asked.lock().unwrap(), 0);
    }

    /// The user can refuse to answer; the failure must reach the model as a
    /// tool error rather than a panic.
    #[test]
    fn question_propagates_ask_failures() {
        let tool = question_tool(|_| Err("session closed".to_string()));
        assert_eq!(
            (tool.handler)(json!({ "question": "q" })).unwrap_err(),
            "session closed"
        );
    }
}
