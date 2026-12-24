//! EHT shared domain types — the single contract every module codes against.
//! Vocabulary follows CONTEXT.md. Do not fork these types; extend them here.
//!
//! Every type that crosses the UI event channel or lands on disk is
//! `camelCase` so `sessions.json` keeps its field names.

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

/// CONTEXT.md: Provider — the jcode runtime route driving a Session.
///
/// EHT retains the Provider selected at creation, but session creation cannot
/// bind it to that Provider; EHT checks the actual runtime route before a turn.
pub type ProviderId = String;

/// jcode's own "pick whatever is authenticated" provider.
pub const AUTO_PROVIDER: &str = "auto";

/// Reasoning effort requested for a jcode SDK session.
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

/// Capability flags for the jcode SDK and its harness API.
// Six independent booleans preserve the `sessions` event shape.
#[expect(clippy::struct_excessive_bools, reason = "sessions event contract")]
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

/// SDK-backed features used by EHT. Fast-mode service-tier selection and
/// explicit Provider binding are not exposed by the jcode SDK.
pub const JCODE_CAPABILITIES: CapabilityFlags = CapabilityFlags {
    supports_native_plan_mode: false,
    supports_mid_session_model_switch: true,
    supports_per_tool_disable: true,
    supports_custom_tool_api: true,
    supports_permission_callback: false,
    native_session_store_verified: true,
};

/// CONTEXT.md: Workspace — project folder opened in EHT; working directory for
/// the SDK session.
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

/// CONTEXT.md: Session — one conversation thread. EHT stores a native SDK
/// session id for attach/resume and remembers the selected Provider, but the
/// SDK cannot bind session creation to a specific Provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    /// EHT-side identity (UUID v4); stable across SDK session rotation.
    pub id: String,
    pub provider: ProviderId,
    pub workspace: Workspace,
    pub status: SessionStatus,
    /// Native jcode session id used with the SDK's `attach_session`.
    pub native_ref: String,
    /// RFC 3339 with milliseconds, matching the previous `toISOString()` index.
    pub created_at: String,
    /// Model id for the next turn; `None` leaves the session default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Retained on disk for wire compatibility; Fast mode is unavailable via
    /// the current SDK and is rejected by the app.
    #[serde(default)]
    pub fast_mode: bool,
    /// The effort the user chose with `/effort`; `None` leaves it to the model
    /// spec and the config.
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The effort of the model spec in use, if it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_effort: Option<ReasoningEffort>,
    /// EHT set an effort on the native session, so it has to remove it when
    /// none applies any more.
    #[serde(default)]
    pub effort_sent: bool,
    /// `Some(true)` until a prompt is in the native session, which therefore
    /// may be replaced when jcode no longer has it. `None` in an index written
    /// before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsent: Option<bool>,
    /// For a Session without a `model`: the runtime's model from before the
    /// first fallback switch, set again when a turn starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_model: Option<String>,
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
