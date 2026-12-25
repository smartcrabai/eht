//! YAML configuration: a user file and an optional per-Workspace file.
//!
//! - User: `$XDG_CONFIG_HOME/eht/config.yaml`, else `~/.config/eht/config.yaml`.
//! - Workspace: `<workspace>/.eht/config.yaml`.
//!
//! Every field is optional; a Workspace value replaces the user value field by
//! field. Unknown keys and mistyped values are errors that name the file, so a
//! typo never silently falls back to a default: callers stop on the error.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;

use crate::models::ModelSpec;
use crate::types::{ReasoningEffort, VisibilityMode, VisibilitySettings};

const CONFIG_FILE: &str = "config.yaml";

/// One parsed `config.yaml`, or the merge of several.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub models: ModelsConfig,
    pub hooks: HooksConfig,
    pub routing: RoutingConfig,
    pub modes: ModesConfig,
    pub ui: UiConfig,
    #[serde(rename = "loop")]
    pub loops: LoopConfig,
}

/// The budgets of `/loop` (ADR-0031). Unset keeps the built-in limit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoopConfig {
    /// Repetitions of one loop; unset allows 20.
    pub max_runs: Option<u32>,
    /// Minutes a loop may run; unset allows 120.
    pub max_minutes: Option<u64>,
    /// Input plus output tokens of the loop's turns; unset allows 2000000.
    pub max_tokens: Option<u64>,
}

/// Models applied to newly created Sessions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfig {
    /// Model for new Sessions; unset keeps the jcode session default.
    pub default: Option<ModelSpec>,
    /// Models a turn continues on, in order, when its model fails; unset or
    /// empty turns fallback off.
    pub fallback: Option<Vec<ModelSpec>>,
    /// Model for the planning phase of `PlanGoal`; unset uses `default`.
    pub plan: Option<ModelSpec>,
    /// Model for `eht_subagent` child sessions; unset uses the parent's.
    pub subagent: Option<ModelSpec>,
    /// Models a child session continues on; unset uses `fallback`, empty turns
    /// it off.
    pub subagent_fallback: Option<Vec<ModelSpec>>,
    /// Model for the read-only advisor; unset disables the advisor.
    pub advisor: Option<ModelSpec>,
    /// Reasoning effort of a model spec that names none; unset keeps the jcode default.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// One hook command line or several in declaration order; both YAML shapes
/// (`hook: "cmd"` and `hook: ["cmd1", "cmd2"]`) mean the same.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum HookCommands {
    /// No hook configured.
    #[default]
    None,
    /// One command line.
    One(String),
    /// Several command lines in declaration order.
    Many(Vec<String>),
}

impl HookCommands {
    /// The command lines as a flat list, empty entries included — the runner
    /// skips blanks exactly like jcode does.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::One(line) => vec![line.clone()],
            Self::Many(lines) => lines.clone(),
        }
    }
}

/// Lifecycle hooks around EHT-executed custom tools (PR11, ADR-0024); the
/// contract mirrors jcode's HOOKS.md.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HooksConfig {
    /// Synchronous gate before every custom tool; exit 2 or a JSON deny blocks.
    pub pre_tool: HookCommands,
    /// Fire-and-forget observer after every custom tool.
    pub post_tool: HookCommands,
    /// Gate timeout in milliseconds; unset uses 5000.
    pub pre_tool_timeout_ms: Option<u64>,
}

/// Jev model routing (PR10): unset or empty `candidates` disables routing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingConfig {
    /// The models Jev may pick; empty means no routing.
    pub candidates: Option<Vec<ModelSpec>>,
    /// The decision model; unset uses `typesafe/jev-1.13`.
    pub jev: Option<String>,
}

/// `Interactive` / `PlanGoal` behavior and the optional gates around it.
/// Every field is optional in YAML; resolution happens at the use site.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModesConfig {
    /// Mode new Sessions start in.
    pub default: Option<DefaultMode>,
    /// Interrogate with `eht_question` before presenting a plan.
    pub grilling: Option<bool>,
    /// Quint specification gate before coding (PR6 wires the check itself).
    pub quint: Option<bool>,
    /// Alloy specification gate before coding (PR6 wires the check itself).
    pub alloy: Option<bool>,
    /// Finish gate: shell commands (e.g. the project's test run) that must
    /// pass in the workspace before a SKILL.state run may complete.
    pub finish: Option<Vec<String>>,
}

/// The mode a Session starts in (CONTEXT.md).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultMode {
    #[default]
    Interactive,
    PlanGoal,
}

impl DefaultMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::PlanGoal => "plangoal",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub visibility: VisibilityConfig,
}

/// Initial Visibility Mode per category (CONTEXT.md).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VisibilityConfig {
    pub tool_call: Option<VisibilityMode>,
    pub user_output: Option<VisibilityMode>,
    pub thought: Option<VisibilityMode>,
    pub rolling_max_lines: Option<u32>,
}

impl Config {
    /// Field-wise merge: every value set in `over` replaces the one in `self`.
    /// A field that turns a check on belongs in folder trust too
    /// (`trust::weakened`), or a Workspace could turn it off unasked.
    #[must_use]
    pub fn merge(self, over: Self) -> Self {
        let visibility = over.ui.visibility;
        let base = self.ui.visibility;
        Self {
            loops: LoopConfig {
                max_runs: over.loops.max_runs.or(self.loops.max_runs),
                max_minutes: over.loops.max_minutes.or(self.loops.max_minutes),
                max_tokens: over.loops.max_tokens.or(self.loops.max_tokens),
            },
            routing: RoutingConfig {
                candidates: over.routing.candidates.or(self.routing.candidates),
                jev: over.routing.jev.or(self.routing.jev),
            },
            hooks: HooksConfig {
                pre_tool: if matches!(over.hooks.pre_tool, HookCommands::None) {
                    self.hooks.pre_tool
                } else {
                    over.hooks.pre_tool
                },
                post_tool: if matches!(over.hooks.post_tool, HookCommands::None) {
                    self.hooks.post_tool
                } else {
                    over.hooks.post_tool
                },
                pre_tool_timeout_ms: over
                    .hooks
                    .pre_tool_timeout_ms
                    .or(self.hooks.pre_tool_timeout_ms),
            },
            models: ModelsConfig {
                default: over.models.default.or(self.models.default),
                fallback: over.models.fallback.or(self.models.fallback),
                plan: over.models.plan.or(self.models.plan),
                subagent: over.models.subagent.or(self.models.subagent),
                subagent_fallback: over
                    .models
                    .subagent_fallback
                    .or(self.models.subagent_fallback),
                advisor: over.models.advisor.or(self.models.advisor),
                reasoning_effort: over
                    .models
                    .reasoning_effort
                    .or(self.models.reasoning_effort),
            },
            modes: ModesConfig {
                default: over.modes.default.or(self.modes.default),
                grilling: over.modes.grilling.or(self.modes.grilling),
                quint: over.modes.quint.or(self.modes.quint),
                alloy: over.modes.alloy.or(self.modes.alloy),
                finish: over.modes.finish.or(self.modes.finish),
            },
            ui: UiConfig {
                visibility: VisibilityConfig {
                    tool_call: visibility.tool_call.or(base.tool_call),
                    user_output: visibility.user_output.or(base.user_output),
                    thought: visibility.thought.or(base.thought),
                    rolling_max_lines: visibility.rolling_max_lines.or(base.rolling_max_lines),
                },
            },
        }
    }

    /// The built-in Visibility defaults with the configured overrides applied.
    #[must_use]
    pub fn visibility(&self) -> VisibilitySettings {
        let defaults = VisibilitySettings::default();
        let configured = &self.ui.visibility;
        VisibilitySettings {
            tool_call: configured.tool_call.unwrap_or(defaults.tool_call),
            user_output: configured.user_output.unwrap_or(defaults.user_output),
            thought: configured.thought.unwrap_or(defaults.thought),
            rolling_max_lines: configured
                .rolling_max_lines
                .unwrap_or(defaults.rolling_max_lines),
        }
    }
}

/// `$XDG_CONFIG_HOME/eht`, else `~/.config/eht`; `None` without a home.
#[must_use]
pub fn user_config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| home::home_dir().map(|home| home.join(".config")))
        .map(|dir| dir.join("eht"))
}

/// Parse one `config.yaml`; a missing file is an empty config.
///
/// # Errors
///
/// Returns an error naming the file when it is unreadable, is not valid YAML,
/// or contains an unknown key or a mistyped value. The message gives the line
/// and column but never quotes the file.
pub fn load_file(path: &Path) -> Result<Config> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(err) => {
            return Err(anyhow::Error::new(err).context(format!("reading {}", path.display())));
        }
    };
    parse(path, &raw)
}

/// [`load_file`] for content already read.
///
/// # Errors
///
/// As [`load_file`].
pub(crate) fn parse(path: &Path, raw: &str) -> Result<Config> {
    if raw.trim().is_empty() {
        return Ok(Config::default());
    }
    serde_saphyr::from_str(raw).map_err(|error| {
        anyhow::anyhow!(
            "invalid config {}: {}",
            path.display(),
            parse_problem(&error)
        )
    })
}

/// Where the parser stopped and why. Its own report quotes the source lines
/// and the offending value, either of which may hold a secret.
fn parse_problem(error: &serde_saphyr::Error) -> String {
    use serde_saphyr::{DefaultMessageFormatter, Error, MessageFormatter as _};

    // A misspelled word helps; anything else could be a token.
    let word = |name: &str| {
        let plain = name.len() <= 24 && name.chars().all(|c| c.is_ascii_alphabetic() || c == '_');
        if plain {
            name.to_string()
        } else {
            "…".to_string()
        }
    };
    let list = |names: &[&str]| format!("`{}`", names.join("`, `"));
    let error = error.original_error();
    let what = match error {
        Error::SerdeUnknownField {
            field, expected, ..
        } => format!(
            "unknown field `{}`, expected one of {}",
            word(field),
            list(expected)
        ),
        Error::SerdeUnknownVariant {
            variant, expected, ..
        } => format!(
            "unknown variant `{}`, expected one of {}",
            word(variant),
            list(expected)
        ),
        Error::SerdeInvalidType { expected, .. } => format!("invalid type, expected {expected}"),
        Error::SerdeInvalidValue { expected, .. } => format!("invalid value, expected {expected}"),
        Error::DuplicateMappingKey { .. } => "duplicate mapping key".to_string(),
        // Whatever else is quoted comes from the file.
        other => DefaultMessageFormatter
            .format_message(other)
            .split(['`', '"'])
            .next()
            .unwrap_or_default()
            .to_string(),
    };
    match error.location() {
        Some(at) => format!("error: line {} column {}: {what}", at.line(), at.column()),
        None => format!("error: {what}"),
    }
}

/// The user config alone; empty without a config directory.
///
/// # Errors
///
/// As [`load_file`].
pub(crate) fn load_user(user_dir: Option<&Path>) -> Result<Config> {
    match user_dir {
        Some(dir) => load_file(&dir.join(CONFIG_FILE)),
        None => Ok(Config::default()),
    }
}

/// The user config merged with an optional Workspace config.
///
/// # Errors
///
/// Returns the first error from [`load_file`].
pub fn load(user_dir: Option<&Path>, workspace: Option<&Path>) -> Result<Config> {
    let user = load_user(user_dir)?;
    let Some(workspace) = workspace else {
        return Ok(user);
    };
    Ok(user.merge(load_file(&workspace.join(".eht").join(CONFIG_FILE))?))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn write(dir: &Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn workspace_values_override_user_values_field_by_field() {
        let user = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        write(
            user.path(),
            "config.yaml",
            "models:\n  default: user-model\n  reasoning_effort: high\nui:\n  visibility:\n    thought: full\n",
        );
        write(
            ws.path(),
            ".eht/config.yaml",
            "models:\n  default: ws-model\n",
        );

        let config = load(Some(user.path()), Some(ws.path())).unwrap();
        assert_eq!(config.models.default, ModelSpec::parse("ws-model").ok());
        assert_eq!(config.models.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(config.visibility().thought, VisibilityMode::Full);
        assert_eq!(
            config.visibility().tool_call,
            VisibilitySettings::default().tool_call
        );
    }

    #[test]
    fn modes_merge_layered_and_unset_fields_inherit() {
        let user = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        write(
            user.path(),
            "config.yaml",
            "modes:\n  default: plangoal\n  grilling: true\n  quint: true\n",
        );
        write(ws.path(), ".eht/config.yaml", "modes:\n  alloy: true\n");

        let config = load(Some(user.path()), Some(ws.path())).unwrap();
        assert_eq!(config.modes.default, Some(DefaultMode::PlanGoal));
        assert_eq!(config.modes.grilling, Some(true));
        // quint is a workspace override candidate but unset there — inherits.
        assert_eq!(config.modes.quint, Some(true));
        assert_eq!(config.modes.alloy, Some(true));

        // An explicit workspace `interactive` beats the user `plangoal`.
        write(
            ws.path(),
            ".eht/config.yaml",
            "modes:\n  default: interactive\n",
        );
        let config = load(Some(user.path()), Some(ws.path())).unwrap();
        assert_eq!(config.modes.default, Some(DefaultMode::Interactive));
    }

    #[test]
    fn every_model_field_takes_a_spec_in_both_forms() {
        use ReasoningEffort::{High, Low, Max, Medium, None as Off};

        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "config.yaml",
            "models:\n  default: claude-opus-5-6:low\n  \
             fallback: [llama3:8b, {model: \"a:thinking\", reasoning_effort: high}]\n  \
             plan: {model: \"b:low\"}\n  subagent: c:max\n  \
             advisor:\n    model: d\n    reasoning_effort: medium\n\
             routing:\n  candidates:\n    - e:none\n    - {model: f}\n  jev: vendor/jev:beta\n",
        );
        let config = load(Some(dir.path()), None).unwrap();
        let shown = |spec: Option<ModelSpec>| spec.map(|spec| (spec.model, spec.effort));
        let is = |id: &str, effort| Some((id.to_string(), effort));
        let models = config.models;
        assert_eq!(shown(models.default), is("claude-opus-5-6", Some(Low)));
        let fallback = models.fallback.unwrap();
        assert_eq!(shown(Some(fallback[0].clone())), is("llama3:8b", None));
        assert_eq!(
            shown(Some(fallback[1].clone())),
            is("a:thinking", Some(High))
        );
        assert_eq!(shown(models.plan), is("b:low", None));
        assert_eq!(shown(models.subagent), is("c", Some(Max)));
        assert_eq!(shown(models.advisor), is("d", Some(Medium)));
        let candidates = config.routing.candidates.unwrap();
        assert_eq!(shown(Some(candidates[0].clone())), is("e", Some(Off)));
        assert_eq!(shown(Some(candidates[1].clone())), is("f", None));
        assert_eq!(config.routing.jev.as_deref(), Some("vendor/jev:beta"));
    }

    #[test]
    fn a_bad_suffix_names_the_efforts_and_the_split_form() {
        let dir = tempfile::tempdir().unwrap();
        for body in [
            "models:\n  default: sk9-FAKE:hgih\n",
            "models:\n  fallback: [sk9-FAKE:hgih]\n",
            "routing:\n  candidates:\n    - sk9-FAKE:hgih\n",
        ] {
            write(dir.path(), "config.yaml", body);
            let message = format!("{:#}", load(Some(dir.path()), None).unwrap_err());
            for part in [
                "error: line ",
                "none, minimal, low, medium, high, xhigh, max",
                "{model: your-model-id, reasoning_effort: low}",
            ] {
                assert!(message.contains(part), "{body}: {message}");
            }
            assert!(!message.contains("FAKE"), "{body}: {message}");
        }
    }

    #[test]
    fn missing_and_empty_files_are_empty_configs() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load(Some(dir.path()), Some(dir.path())).unwrap(),
            Config::default()
        );
        write(dir.path(), "config.yaml", "\n");
        assert_eq!(load(Some(dir.path()), None).unwrap(), Config::default());
        assert_eq!(load(None, None).unwrap(), Config::default());
    }

    #[test]
    fn unknown_keys_and_wrong_types_name_the_file() {
        let dir = tempfile::tempdir().unwrap();
        for body in [
            "modles:\n  default: x\n",
            "models:\n  defualt: x\n",
            "models:\n  reasoning_effort: extreme\n",
            "ui:\n  visibility:\n    rolling_max_lines: many\n",
        ] {
            write(dir.path(), "config.yaml", body);
            let err = load(Some(dir.path()), None).unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.contains(&dir.path().join("config.yaml").display().to_string()),
                "{body}: {message}"
            );
        }
    }

    #[test]
    fn errors_point_at_the_line_without_repeating_values() {
        let dir = tempfile::tempdir().unwrap();
        for body in [
            "models:\n  default: x\n  token: sk-FAKE1\n",
            "api_key: sk-FAKE2\n",
            "models:\n  default: \"sk-FAKE3\nhooks: [\n",
            "models:\n  reasoning_effort: sk-FAKE4\n",
            "ui:\n  visibility:\n    rolling_max_lines: sk-FAKE5\n",
            "modes:\n  finish: sk-FAKE6\n",
            "hooks:\n  pre_tool: {token: sk-FAKE7}\n",
            "sk-FAKE8: 1\n",
            "models:\n  default: *sk-FAKE9\n",
            "modes:\n  default: sk-FAKE10\n",
            "models:\n  sk-FAKE11: 1\n  sk-FAKE11: 2\n",
            "hooks:\n  pre_tool_timeout_ms: sk-FAKE12\n",
            "modes:\n  reasoning`sk-FAKE13`: 1\n",
        ] {
            write(dir.path(), "config.yaml", body);
            let message = format!("{:#}", load(Some(dir.path()), None).unwrap_err());
            assert!(message.contains("error: line "), "{body}: {message}");
            assert!(!message.contains("FAKE"), "{body}: {message}");
        }
    }

    #[test]
    fn an_unreadable_file_is_an_error_not_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("config.yaml")).unwrap();
        let message = format!("{:#}", load(Some(dir.path()), None).unwrap_err());
        assert!(message.starts_with("reading "), "{message}");
    }
}
