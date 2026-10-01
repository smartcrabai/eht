//! ADR-0004: Plan Mode limits mutating built-in tools through the SDK session
//! tool allowlist and supplies EHT's plan-presentation custom tool.
//!
//! The SDK exposes no named `minimal` profile setting, so EHT reproduces
//! jcode's minimal built-in allowlist, applies its write-tool denylist, and
//! verifies the result with `list_tools` before sending a turn.
//!
//! Vocabulary follows CONTEXT.md: Provider, Plan Mode, Capability Flags.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tools::EhtTool;
use crate::types::as_finite_integral;

/// The EHT plan tool name (ADR-0004).
pub const EHT_PLAN_TOOL: &str = "eht_plan";

/// Write-class jcode tools disabled while Plan Mode is active.
pub const PLAN_MODE_DISABLED_TOOLS: [&str; 7] = [
    "bash",
    "write",
    "edit",
    "replace",
    "multiedit",
    "apply_patch",
    "patch",
];

/// A decision made through the EHT plan tool: the presented plan plus the
/// 1-based option index and its label. Carries the whole `tool.plan` payload so
/// the app layer never re-parses the model's tool input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanDecision {
    /// Short plan title.
    pub title: String,
    /// The plan rendered as HTML.
    pub html: String,
    /// The five choice labels offered.
    pub options: Vec<String>,
    /// 1-based index of the chosen option (1..=5).
    pub choice: u8,
    /// `options[choice - 1]`.
    pub label: String,
}

/// Number of choices the plan tool demands — the plan UI renders exactly five.
const PLAN_OPTION_COUNT: usize = 5;

/// Build the EHT plan tool.
///
/// The handler validates the model's input and then calls `on_decision`
/// synchronously, before returning, so the UI has the plan in hand by the time
/// the model sees the tool result. Invalid input rejects without firing
/// `on_decision`.
#[must_use]
pub fn plan_tool(on_decision: impl Fn(PlanDecision) + Send + Sync + 'static) -> EhtTool {
    EhtTool {
        name: EHT_PLAN_TOOL.to_string(),
        description: "Present the plan for approval: rendered HTML plus exactly 5 choices. \
                      Choose one option (1..5) to commit to it."
            .to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "Short plan title." },
                "html": {
                    "type": "string",
                    "description": "The plan rendered as HTML."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 5,
                    "maxItems": 5,
                    "description": "Exactly 5 choice labels."
                },
                "choice": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 5,
                    "description": "1-based index of the chosen option."
                }
            },
            "required": ["title", "html", "options", "choice"]
        }),
        handler: Arc::new(move |input| {
            let decision = as_decision(&input)?;
            let result = json!({
                "ok": true,
                "choice": decision.choice,
                "label": decision.label,
            });
            on_decision(decision);
            Ok(result)
        }),
    }
}

/// Validate an `eht_plan` payload. Error wording is part of the tool contract:
/// the model reads it and retries, so it must not drift.
fn as_decision(input: &Value) -> Result<PlanDecision, String> {
    let fields = input
        .as_object()
        .ok_or_else(|| "eht_plan: title and html must be strings".to_string())?;

    let (Some(title), Some(html)) = (
        fields.get("title").and_then(Value::as_str),
        fields.get("html").and_then(Value::as_str),
    ) else {
        return Err("eht_plan: title and html must be strings".to_string());
    };

    let options: Option<Vec<String>> = fields
        .get("options")
        .and_then(Value::as_array)
        .filter(|items| items.len() == PLAN_OPTION_COUNT)
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect()
        });
    let options =
        options.ok_or_else(|| "eht_plan: options must be exactly 5 strings".to_string())?;

    let choice = fields
        .get("choice")
        .and_then(as_finite_integral)
        .and_then(|n| u8::try_from(n).ok())
        .filter(|n| (1..=5).contains(n))
        .ok_or_else(|| "eht_plan: choice must be an integer in 1..5".to_string())?;

    let label = options
        .get(usize::from(choice) - 1)
        .ok_or_else(|| "eht_plan: choice must be an integer in 1..5".to_string())?
        .clone();

    Ok(PlanDecision {
        title: title.to_string(),
        html: html.to_string(),
        options,
        choice,
        label,
    })
}

/// Result of [`apply_plan_mode`], surfaced to the webview by `set_plan_mode`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanModeResult {
    /// True when Plan Mode forcing is in effect for the next turn.
    pub enforced: bool,
    /// Tool names disabled by the next SDK session configuration.
    pub denied_tools: Vec<String>,
}

/// Plan Mode is enforced through an SDK `ToolConfiguration` allowlist and
/// denylist; the session tool inventory is verified before each turn.
#[must_use]
pub fn apply_plan_mode(active: bool) -> PlanModeResult {
    if active {
        PlanModeResult {
            enforced: true,
            denied_tools: PLAN_MODE_DISABLED_TOOLS
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
        }
    } else {
        PlanModeResult {
            enforced: false,
            denied_tools: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Mutex;

    use super::*;

    fn options() -> Value {
        json!(["a", "b", "c", "d", "e"])
    }

    /// The schema is the model's only description of the plan tool; drift
    /// changes what it sends. Compared against the shipped `plan_mode.ts`.
    #[test]
    fn plan_schema_matches_the_shipped_schema() {
        let expected: Value = serde_json::from_str(
            r#"{
              "type": "object",
              "properties": {
                "title": { "type": "string", "description": "Short plan title." },
                "html": { "type": "string", "description": "The plan rendered as HTML." },
                "options": {
                  "type": "array",
                  "items": { "type": "string" },
                  "minItems": 5,
                  "maxItems": 5,
                  "description": "Exactly 5 choice labels."
                },
                "choice": {
                  "type": "integer",
                  "minimum": 1,
                  "maximum": 5,
                  "description": "1-based index of the chosen option."
                }
              },
              "required": ["title", "html", "options", "choice"]
            }"#,
        )
        .unwrap();
        let tool = plan_tool(|_| {});
        assert_eq!(tool.name, "eht_plan");
        assert_eq!(tool.input_schema, expected);
        assert!(
            serde_json::to_string(&tool.input_schema)
                .unwrap()
                .contains(r#"["title","html","options","choice"]"#)
        );
    }

    #[test]
    fn plan_decision_reaches_the_callback_with_the_matching_label() {
        let seen: Arc<Mutex<Vec<PlanDecision>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let tool = plan_tool(move |decision| sink.lock().unwrap().push(decision));

        let out = (tool.handler)(json!({
            "title": "Ship it",
            "html": "<p>plan</p>",
            "options": options(),
            "choice": 3.0
        }))
        .unwrap();

        assert_eq!(out, json!({ "ok": true, "choice": 3, "label": "c" }));
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0],
            PlanDecision {
                title: "Ship it".to_string(),
                html: "<p>plan</p>".to_string(),
                options: vec![
                    "a".to_string(),
                    "b".to_string(),
                    "c".to_string(),
                    "d".to_string(),
                    "e".to_string()
                ],
                choice: 3,
                label: "c".to_string(),
            }
        );
    }

    #[test]
    fn plan_rejects_invalid_input_without_firing_the_callback() {
        let fired = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&fired);
        let tool = plan_tool(move |_| *counter.lock().unwrap() += 1);
        let call = |input: Value| (tool.handler)(input).unwrap_err();

        for input in [
            Value::Null,
            json!({}),
            json!({ "html": "<p/>", "options": options(), "choice": 1 }),
            json!({ "title": 1, "html": "<p/>", "options": options(), "choice": 1 }),
            json!({ "title": "t", "options": options(), "choice": 1 }),
        ] {
            assert_eq!(call(input), "eht_plan: title and html must be strings");
        }

        for bad_options in [
            Value::Null,
            json!("a"),
            json!(["a", "b", "c", "d"]),
            json!(["a", "b", "c", "d", "e", "f"]),
            json!(["a", "b", "c", "d", 5]),
        ] {
            assert_eq!(
                call(json!({ "title": "t", "html": "h", "options": bad_options, "choice": 1 })),
                "eht_plan: options must be exactly 5 strings"
            );
        }

        for bad_choice in [
            Value::Null,
            json!(0),
            json!(-1),
            json!(6),
            json!(4_294_967_296.0),
            json!(2.5),
            json!("2"),
        ] {
            assert_eq!(
                call(
                    json!({ "title": "t", "html": "h", "options": options(), "choice": bad_choice })
                ),
                "eht_plan: choice must be an integer in 1..5"
            );
        }

        assert_eq!(*fired.lock().unwrap(), 0);
    }

    /// Plan Mode must deny exactly the write-class tools — a wider set breaks
    /// reading/searching during planning, a narrower one lets the model write.
    #[test]
    fn plan_mode_denies_the_write_class_tools_when_active() {
        let result = apply_plan_mode(true);
        assert!(result.enforced);
        assert_eq!(
            result.denied_tools,
            vec![
                "bash",
                "write",
                "edit",
                "replace",
                "multiedit",
                "apply_patch",
                "patch"
            ]
        );

        let off = apply_plan_mode(false);
        assert!(!off.enforced);
        assert_eq!(off.denied_tools, Vec::<String>::new());
    }

    /// `ui/app.js` reads `deniedTools`; a `snake_case` field would read as
    /// "nothing denied".
    #[test]
    fn plan_mode_result_is_camel_case_on_the_wire() {
        assert_eq!(
            serde_json::to_value(apply_plan_mode(false)).unwrap(),
            json!({ "enforced": false, "deniedTools": [] })
        );
    }
}
