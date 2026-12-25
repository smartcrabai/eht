//! SKILL.state runtime (arXiv:2608.26263, ADR-0017).
//!
//! One step is one jcode turn. The model receives only the invariant
//! procedure spec `P`, the structured state `Σ`, and the latest observation
//! `O`; it ends the turn with `eht_state_update {state_patch, status}`. The
//! patch is an RFC 7396 Merge Patch validated against the schema in `P` —
//! an invalid patch never touches `Σ` — and `null` values delete keys.
//! Reasoning is discarded: before the next step the SDK history is cleared
//! and only the fresh triple is sent.
//!
//! Files live under `<workspace state dir>/state/<session-id>/`
//! ([`crate::dirs::workspace_state_dir`]):
//!
//! - `skill.json` — the spec fixed at activation; `skill.sha256` pins it.
//! - `state.json` — `Σ`, written to a temp file and renamed atomically.
//! - `patches.jsonl` — audit log of applied patches; never sent to the model.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Status the model reports through `eht_state_update`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Continue,
    Done,
    Blocked,
}

impl StepStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Done => "done",
            Self::Blocked => "blocked",
        }
    }
}

/// The invariant procedure spec `P`: instructions plus the JSON Schema of `Σ`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillSpec {
    pub instructions: String,
    pub schema: Value,
}

/// Built-in domain for coding work (CONTEXT.md).
#[must_use]
pub fn coding_spec() -> SkillSpec {
    SkillSpec {
        instructions: concat!(
            "You are executing a long-running coding task with the SKILL.state protocol. ",
            "You receive the procedure P, the structured state Sigma, and the latest observation O. ",
            "Work on exactly one step, then end your turn by calling eht_state_update with ",
            "state_patch (an RFC 7396 merge patch against the state schema) and status ",
            "(continue, done, or blocked). Never restate history; the state carries everything. ",
            "Before reporting done, do a review pass over the work: delete dead code, prefer the ",
            "smallest correct form of every change, and run the project's tests — done is rejected ",
            "while the finish gate fails."
        )
        .to_string(),
        schema: json!({
            "type": "object",
            "properties": {
                "goal": {"type": "string"},
                "plan": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["id", "title", "status"],
                        "properties": {
                            "id": {"type": "string"},
                            "title": {"type": "string"},
                            "status": {"enum": ["pending", "active", "done", "dropped"]}
                        }
                    }
                },
                "decisions": {"type": "array", "items": {"type": "string"}},
                "files": {"type": "array", "items": {"type": "string"}},
                "tests": {
                    "type": "object",
                    "properties": {
                        "cmd": {"type": "string"},
                        "status": {"enum": ["unknown", "passing", "failing"]}
                    }
                },
                "hypotheses_tested": {"type": "array", "items": {"type": "string"}},
                "open_questions": {"type": "array", "items": {"type": "string"}}
            }
        }),
    }
}

/// RFC 7396 Merge Patch: objects merge recursively, any other value —
/// including arrays — replaces, and `null` deletes the key.
pub fn merge_patch(target: &mut Value, patch: &Value) {
    if !patch.is_object() {
        *target = patch.clone();
        return;
    }
    if !target.is_object() {
        *target = json!({});
    }
    let Some(target_map) = target.as_object_mut() else {
        return;
    };
    let Some(patch_map) = patch.as_object() else {
        return;
    };
    for (key, value) in patch_map {
        if value.is_null() {
            target_map.remove(key);
        } else {
            merge_patch(target_map.entry(key.clone()).or_insert(Value::Null), value);
        }
    }
}

/// The file-backed state store of one Session's skill run.
pub struct SkillStore {
    dir: PathBuf,
    /// Compiled once at open/activate; validation itself is cheap per step.
    validator: jsonschema::Validator,
    spec: SkillSpec,
}

impl SkillStore {
    fn dir(state_dir: &Path, session_id: &str) -> PathBuf {
        state_dir.join("state").join(session_id)
    }

    /// Fixes `P` for a new run and writes the initial `Σ`. Fails when a run
    /// already exists — activation is a one-way door.
    ///
    /// # Errors
    ///
    /// Returns an error message when the run exists, the schema is invalid,
    /// the initial state violates it, or the files cannot be written.
    pub fn activate(
        state_dir: &Path,
        session_id: &str,
        spec: &SkillSpec,
        initial: &Value,
    ) -> Result<Self, String> {
        let dir = Self::dir(state_dir, session_id);
        if dir.join("skill.json").exists() {
            return Err("a skill run already exists for this Session".to_string());
        }
        fs::create_dir_all(&dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        let validator = jsonschema::validator_for(&spec.schema)
            .map_err(|e| format!("invalid state schema: {e}"))?;
        if !validator.is_valid(initial) {
            return Err("initial state does not match the schema".to_string());
        }
        let body = serde_json::to_string_pretty(spec).map_err(|e| e.to_string())?;
        write_atomic(&dir.join("skill.json"), body.as_bytes())?;
        write_atomic(
            &dir.join("skill.sha256"),
            sha256_hex(body.as_bytes()).as_bytes(),
        )?;
        write_atomic(
            &dir.join("state.json"),
            serde_json::to_string_pretty(initial)
                .map_err(|e| e.to_string())?
                .as_bytes(),
        )?;
        fs::write(dir.join("patches.jsonl"), b"")
            .map_err(|e| format!("could not write patches.jsonl: {e}"))?;
        Ok(Self {
            dir,
            validator,
            spec: spec.clone(),
        })
    }

    /// Reopens an existing run, verifying the spec hash before trusting any file.
    ///
    /// # Errors
    ///
    /// Returns an error message when the spec does not match its recorded
    /// hash or any file is corrupt.
    pub fn open(state_dir: &Path, session_id: &str) -> Result<Option<Self>, String> {
        let dir = Self::dir(state_dir, session_id);
        let skill_path = dir.join("skill.json");
        if !skill_path.exists() {
            return Ok(None);
        }
        let body = fs::read(&skill_path).map_err(|e| format!("could not read skill.json: {e}"))?;
        let recorded = fs::read_to_string(dir.join("skill.sha256")).unwrap_or_default();
        if recorded.trim() != sha256_hex(&body) {
            return Err("skill.json does not match its recorded hash".to_string());
        }
        let spec: SkillSpec =
            serde_json::from_slice(&body).map_err(|e| format!("corrupt skill.json: {e}"))?;
        let validator = jsonschema::validator_for(&spec.schema)
            .map_err(|e| format!("invalid state schema: {e}"))?;
        Ok(Some(Self {
            dir,
            validator,
            spec,
        }))
    }

    #[must_use]
    pub fn spec(&self) -> &SkillSpec {
        &self.spec
    }

    /// Current `Σ`.
    ///
    /// # Errors
    ///
    /// Returns an error message when the file is missing or corrupt.
    pub fn state(&self) -> Result<Value, String> {
        let body = fs::read(self.dir.join("state.json"))
            .map_err(|e| format!("could not read state.json: {e}"))?;
        serde_json::from_slice(&body).map_err(|e| format!("corrupt state.json: {e}"))
    }

    /// Validate and apply a patch. Returns the new `Σ` on success; on any
    /// failure `Σ` is untouched — an invalid patch never changes the state.
    ///
    /// # Errors
    ///
    /// Returns an error message when the patched state violates the schema
    /// or the files cannot be written.
    pub fn apply(&self, patch: &Value) -> Result<Value, String> {
        let mut state = self.state()?;
        merge_patch(&mut state, patch);
        self.validator
            .validate(&state)
            .map_err(|e| format!("patch rejected: {e}"))?;
        write_atomic(
            &self.dir.join("state.json"),
            serde_json::to_string_pretty(&state)
                .map_err(|e| e.to_string())?
                .as_bytes(),
        )?;
        let mut line = serde_json::to_string(&json!({
            "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "patch": patch,
        }))
        .map_err(|e| e.to_string())?;
        line.push('\n');
        append(&self.dir.join("patches.jsonl"), line.as_bytes())?;
        Ok(state)
    }
}

const STEP_PROMPT_END: &str = "Execute exactly one step, then call eht_state_update.";

/// What EHT sends when a step ended without its state update.
pub(crate) const STEP_NUDGE: &str = "You ended the turn without calling eht_state_update. Call it now with a valid state_patch and status.";

/// Whether EHT, not the user, wrote this message to drive a run.
pub(crate) fn is_step_prompt(text: &str) -> bool {
    text.ends_with(STEP_PROMPT_END) || text == STEP_NUDGE
}

/// The (P, Σ, O) prompt — the only input the model ever sees.
#[must_use]
pub fn step_prompt(spec: &SkillSpec, state: &Value, observation: &str) -> String {
    format!(
        "{}\n\n## State schema\n```json\n{}\n```\n\n## Current state Sigma\n```json\n{}\n```\n\n## Observation O\n{}\n\n{STEP_PROMPT_END}",
        spec.instructions,
        serde_json::to_string_pretty(&spec.schema).unwrap_or_default(),
        serde_json::to_string_pretty(state).unwrap_or_default(),
        observation
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, b| {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("could not rename {}: {e}", tmp.display()))
}

fn append(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("could not open {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("could not append to {}: {e}", path.display()))
}

/// Live status of one Session's run, held in `Inner` (not on disk): terminal
/// states and the invalid-patch retry budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunPhase {
    Active,
    Done,
    Blocked,
}

pub struct RunState {
    /// The verified file-backed store — spec hash checked at open.
    pub store: SkillStore,
    pub phase: Mutex<RunPhase>,
    /// Invalid patches and missing updates so far; bounded by `MAX_RETRIES`.
    pub retries: std::sync::atomic::AtomicU32,
    /// Steps executed in this process run.
    pub steps: std::sync::atomic::AtomicU32,
    /// Whether `eht_state_update` fired in the current turn.
    pub updated_this_turn: Mutex<bool>,
    /// Status of the latest accepted update.
    pub last_status: Mutex<Option<StepStatus>>,
    /// A repetition of `/loop` led to the run, so its steps have its tools.
    pub of_loop: bool,
}

/// Invalid patches tolerated before the run is blocked.
pub const MAX_RETRIES: u32 = 5;
/// Hard step ceiling — a runaway `continue` loop cannot spin forever.
pub const MAX_STEPS: u32 = 10_000;

impl RunState {
    #[must_use]
    pub fn new(store: SkillStore) -> Self {
        Self {
            store,
            phase: Mutex::new(RunPhase::Active),
            retries: std::sync::atomic::AtomicU32::new(0),
            steps: std::sync::atomic::AtomicU32::new(0),
            updated_this_turn: Mutex::new(false),
            last_status: Mutex::new(None),
            of_loop: false,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn merge_patch_merges_objects_replaces_arrays_and_deletes_nulls() {
        let mut target = json!({"a": {"b": 1, "c": 2}, "d": [1, 2], "e": 3});
        merge_patch(
            &mut target,
            &json!({"a": {"c": null, "x": 9}, "d": [3], "e": null}),
        );
        assert_eq!(target, json!({"a": {"b": 1, "x": 9}, "d": [3]}));
        // A scalar patch replaces the whole document.
        merge_patch(&mut target, &json!(42));
        assert_eq!(target, json!(42));
    }

    #[test]
    fn invalid_patch_never_touches_the_state() {
        let workspace = tempfile::tempdir().unwrap();
        let spec = coding_spec();
        let initial = json!({"goal": "g", "plan": []});
        let store = SkillStore::activate(workspace.path(), "s1", &spec, &initial).unwrap();
        // `plan` items require id/title/status — this patch is invalid.
        let bad = json!({"plan": [{"id": "1"}]});
        assert!(store.apply(&bad).is_err());
        assert_eq!(store.state().unwrap(), initial);
        assert_eq!(
            fs::read_to_string(store.dir.join("patches.jsonl")).unwrap(),
            ""
        );
    }

    #[test]
    fn valid_patch_is_applied_atomically_and_logged() {
        let workspace = tempfile::tempdir().unwrap();
        let store = SkillStore::activate(
            workspace.path(),
            "s1",
            &coding_spec(),
            &json!({"goal": "g"}),
        )
        .unwrap();
        let new_state = store
            .apply(&json!({"plan": [{"id": "1", "title": "t", "status": "active"}]}))
            .unwrap();
        assert_eq!(new_state["plan"][0]["status"], "active");
        // Reloading from disk returns the same state.
        let reopened = SkillStore::open(workspace.path(), "s1").unwrap().unwrap();
        assert_eq!(reopened.state().unwrap(), new_state);
        let log = fs::read_to_string(store.dir.join("patches.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 1);
    }

    #[test]
    fn tampered_spec_is_rejected_by_the_hash() {
        let workspace = tempfile::tempdir().unwrap();
        SkillStore::activate(workspace.path(), "s1", &coding_spec(), &json!({})).unwrap();
        fs::write(
            SkillStore::dir(workspace.path(), "s1").join("skill.json"),
            b"{}",
        )
        .unwrap();
        assert!(SkillStore::open(workspace.path(), "s1").is_err());
    }

    #[test]
    fn activation_is_one_way_and_open_returns_none_without_a_run() {
        let workspace = tempfile::tempdir().unwrap();
        assert!(SkillStore::open(workspace.path(), "s1").unwrap().is_none());
        SkillStore::activate(workspace.path(), "s1", &coding_spec(), &json!({})).unwrap();
        assert!(SkillStore::activate(workspace.path(), "s1", &coding_spec(), &json!({})).is_err());
    }

    #[test]
    fn prompt_carries_only_spec_state_and_observation() {
        let prompt = step_prompt(&coding_spec(), &json!({"goal": "g"}), "obs");
        assert!(prompt.contains("Sigma"));
        assert!(prompt.contains("obs"));
        assert!(prompt.contains("eht_state_update"));
    }
}
