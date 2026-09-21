//! EHT shared domain types — the single contract every module codes against.
//! Vocabulary follows CONTEXT.md. Do not fork these types; extend them here.
//!
//! Every type that crosses the Tauri IPC boundary or lands on disk is
//! `camelCase` on the wire so the webview and `<workspace>/.eht/sessions.json`
//! keep the field names they already use.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Convert a finite, non-negative JSON number with no fractional part to a
/// `u64`. JSON numbers such as `1.0` are valid integral inputs for the tools,
/// while fractions, negatives, non-finite values and values outside the
/// representable range are rejected.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the range and integrality checks make these conversions safe"
)]
pub(crate) fn as_finite_integral(value: &serde_json::Value) -> Option<u64> {
    if let Some(integer) = value.as_u64() {
        return Some(integer);
    }
    let number = value.as_f64()?;
    if !number.is_finite()
        || number.is_sign_negative()
        || number.fract() != 0.0
        || number >= 18_446_744_073_709_551_616.0
    {
        return None;
    }
    Some(number as u64)
}

/// CONTEXT.md: Provider — the jcode provider driving a Session.
///
/// ADR-0011: EHT drives exactly one Provider (jcode), so this is jcode's own
/// provider id verbatim (`claude`, `openai`, `copilot`, `auto`, …). EHT never
/// invents aliases or normalizes the namespace.
pub type ProviderId = String;

/// jcode's own "pick whatever is authenticated" provider.
pub const AUTO_PROVIDER: &str = "auto";
/// Reasoning effort requested for the next jcode turn.
///
/// `None` is an explicit `"none"` setting; an absent `Option` leaves jcode's
/// configured default untouched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    /// jcode's canonical lowercase environment value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// CONTEXT.md: Session Status shown in the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionStatus {
    Running,
    WaitingForInput,
    Idle,
    Error,
}

/// CONTEXT.md: Capability Flags. ADR-0011 collapses these from a per-Adapter
/// declaration to the fixed set of facts about `jcode run`; the UI still
/// branches on them (model form, plan-mode affordance).
// Six independent booleans is the wire shape the webview already consumes
// (`caps.supportsMidSessionModelSwitch` etc.); collapsing them into a bitflag
// or sub-structs would only rename fields the frontend reads.
#[expect(
    clippy::struct_excessive_bools,
    reason = "wire contract with the webview"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityFlags {
    pub supports_native_plan_mode: bool,
    pub supports_mid_session_model_switch: bool,
    pub supports_per_tool_disable: bool,
    pub supports_custom_tool_api: bool,
    pub supports_permission_callback: bool,
    pub native_session_store_verified: bool,
}

/// What `jcode run` actually supports (verified against jcode 0.84.0):
/// - no native plan tool to strip, and no permission-callback layer;
/// - `--model` is re-read per turn, so a switch takes effect on the next turn;
/// - `--disabled-tools` / `--tools` give real per-tool exclusion (ADR-0004);
/// - custom tools only via stdio MCP (ADR-0012);
/// - `--resume <id>` against `$JCODE_HOME/sessions/<id>.json` (ADR-0001).
pub const JCODE_CAPABILITIES: CapabilityFlags = CapabilityFlags {
    supports_native_plan_mode: false,
    supports_mid_session_model_switch: true,
    supports_per_tool_disable: true,
    supports_custom_tool_api: false,
    supports_permission_callback: false,
    native_session_store_verified: true,
};

/// CONTEXT.md: Workspace — project folder opened in EHT; cwd for jcode runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    /// Absolute path. `WorkspaceStore::open` rejects anything relative.
    pub path: PathBuf,
}

impl Workspace {
    /// Borrowed view of the workspace path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.path
    }
}

/// CONTEXT.md: Session — one conversation thread, bound for life to the
/// Provider chosen at creation (ADR-0002), resumed through jcode's own
/// on-disk session file (ADR-0001).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    /// EHT-side identity (UUID v4); stable across jcode session rotation.
    pub id: String,
    pub provider: ProviderId,
    pub workspace: Workspace,
    pub status: SessionStatus,
    /// jcode `session_id` from the `start`/`done` event; `--resume` argument.
    /// Empty until the first turn settles.
    pub native_ref: String,
    /// RFC 3339 with milliseconds, matching the previous `toISOString()` index.
    pub created_at: String,
    /// `-m` for the next turn; `None` leaves jcode's configured default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `true` opts the next turn into `OpenAI` priority processing.
    #[serde(default)]
    pub fast_mode: bool,
    /// Explicit per-session reasoning effort; `None` inherits jcode config.
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// CONTEXT.md: Visibility Mode per output category.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VisibilityMode {
    Hidden,
    Rolling,
    Full,
}

/// CONTEXT.md: the three independently-controlled output categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VisibilityCategory {
    ToolCall,
    UserOutput,
    Thought,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisibilitySettings {
    pub tool_call: VisibilityMode,
    pub user_output: VisibilityMode,
    pub thought: VisibilityMode,
    pub rolling_max_lines: u32,
}

impl Default for VisibilitySettings {
    fn default() -> Self {
        Self {
            tool_call: VisibilityMode::Rolling,
            user_output: VisibilityMode::Rolling,
            thought: VisibilityMode::Hidden,
            rolling_max_lines: 50,
        }
    }
}

impl VisibilitySettings {
    /// Mode configured for one category.
    #[must_use]
    pub fn mode(&self, category: VisibilityCategory) -> VisibilityMode {
        match category {
            VisibilityCategory::ToolCall => self.tool_call,
            VisibilityCategory::UserOutput => self.user_output,
            VisibilityCategory::Thought => self.thought,
        }
    }

    /// Overwrites the mode of one category.
    pub fn set_mode(&mut self, category: VisibilityCategory, mode: VisibilityMode) {
        match category {
            VisibilityCategory::ToolCall => self.tool_call = mode,
            VisibilityCategory::UserOutput => self.user_output = mode,
            VisibilityCategory::Thought => self.thought = mode,
        }
    }
}

/// Content kinds a Grid Block may carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContentType {
    Html,
    Markdown,
    Text,
    Image,
}

/// CONTEXT.md: Grid Block — one content region for the HTML tool.
/// Coordinates are 0-indexed from the top-left.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GridBlock {
    pub row: u32,
    pub col: u32,
    pub col_span: u32,
    pub row_span: u32,
    pub content_type: ContentType,
    pub content: String,
}
