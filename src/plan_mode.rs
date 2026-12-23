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

/// A plan presented through the EHT plan tool. The model proposes; the user
/// decides (owner answer, PR5): the tool carries no chosen option any more.
/// Carries the whole validated input so the app layer never re-parses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanProposal {
    /// Short plan title.
    pub title: String,
    /// The plan rendered as HTML.
    pub html: String,
    /// The five choice labels offered.
    pub options: Vec<String>,
}

/// Number of choices the plan tool demands — the plan UI renders exactly five.
const PLAN_OPTION_COUNT: usize = 5;

/// Build the EHT plan tool.
///
/// The handler validates the model's input, then `on_proposal` blocks on the
/// user's verdict in the app layer: picking an option approves, free text is
/// revision feedback for the model.
#[must_use]
pub fn plan_tool(
    on_proposal: impl Fn(PlanProposal) -> Result<Value, String> + Send + Sync + 'static,
) -> EhtTool {
    EhtTool {
        name: EHT_PLAN_TOOL.to_string(),
        description:
            "Present the plan for the user's approval: rendered HTML plus exactly 5 choices. \
                      The user picks one or replies with revision feedback."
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
                }
            },
            "required": ["title", "html", "options"]
        }),
        handler: Arc::new(move |input| {
            let proposal = as_proposal(&input)?;
            on_proposal(proposal)
        }),
    }
}

/// Validate an `eht_plan` payload. Error wording is part of the tool contract:
/// the model reads it and retries, so it must not drift.
pub(crate) fn as_proposal(input: &Value) -> Result<PlanProposal, String> {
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

    Ok(PlanProposal {
        title: title.to_string(),
        html: html.to_string(),
        options,
    })
}

/// Result of [`apply_plan_mode`], returned by `set_plan_mode`.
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

    use super::*;

    fn options() -> Value {
        json!(["a", "b", "c", "d", "e"])
    }

    /// The schema is the model's only description of the plan tool; drift
    /// changes what it sends.
    #[test]
    fn plan_schema_matches_the_shipped_schema() {
        let expected: Value = serde_json::from_str(
            r#"{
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
                }
              },
              "required": ["title", "html", "options"]
            }"#,
        )
        .unwrap();
        let tool = plan_tool(|_| Ok(json!({})));
        assert_eq!(tool.name, "eht_plan");
        assert_eq!(tool.input_schema, expected);
    }

    #[test]
    fn proposal_reaches_the_callback_which_decides_the_result() {
        let tool = plan_tool(|proposal| {
            assert_eq!(proposal.title, "t");
            assert_eq!(proposal.options, ["a", "b", "c", "d", "e"]);
            Ok(json!({ "ok": true, "choice": 3, "label": "c" }))
        });
        let out = (tool.handler)(json!({
            "title": "t",
            "html": "<p>x</p>",
            "options": options(),
        }))
        .unwrap();
        assert_eq!(out, json!({ "ok": true, "choice": 3, "label": "c" }));
    }

    #[test]
    fn plan_rejects_invalid_input_without_firing_the_callback() {
        let tool = plan_tool(|_| panic!("invalid input must not fire the callback"));
        let call = |input: Value| (tool.handler)(input).unwrap_err();
        for bad in [
            json!({ "html": "<p/>", "options": options() }),
            json!({ "title": 1, "html": "<p/>", "options": options() }),
            json!({ "title": "t", "options": options() }),
        ] {
            assert_eq!(call(bad), "eht_plan: title and html must be strings");
        }
        for bad_options in [
            json!(["a", "b", "c", "d"]),
            json!(["a", "b", "c", "d", "e", "f"]),
            json!(["a", 1, "c", "d", "e"]),
        ] {
            assert_eq!(
                call(json!({ "title": "t", "html": "h", "options": bad_options })),
                "eht_plan: options must be exactly 5 strings"
            );
        }
    }

    #[test]
    fn plan_mode_denies_the_write_class_tools_when_active() {
        let result = apply_plan_mode(true);
        assert!(result.enforced);
        for name in ["bash", "write", "edit", "apply_patch"] {
            assert!(
                result.denied_tools.iter().any(|tool| tool == name),
                "{name} missing"
            );
        }
        let inactive = apply_plan_mode(false);
        assert!(!inactive.enforced);
        assert_eq!(inactive.denied_tools, Vec::<String>::new());
    }

    #[test]
    fn plan_mode_result_is_camel_case_on_the_wire() {
        let json = serde_json::to_value(apply_plan_mode(true)).unwrap();
        assert!(json.get("deniedTools").is_some(), "{json}");
    }
}
