//! Session/Workspace domain services (CONTEXT.md).
//!
//! - ADR-0001: EHT stores native jcode SDK session ids in its own workspace
//!   index and never parses jcode's conversation store.
//! - ADR-0002: EHT remembers a Session's selected Provider, though the current
//!   SDK cannot bind session creation to that Provider.
//!
//! Stores are touched from UI action and SDK worker threads, so their
//! interior state sits behind a `Mutex`. Poisoned state is recovered rather
//! than escalated because losing the sidebar would be worse than continuing.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Result, anyhow, bail};
use chrono::SecondsFormat;

use crate::models::ModelSpec;
use crate::types::{ProviderId, ReasoningEffort, Session, SessionStatus, Workspace};

/// EHT's own session index, relative to the workspace's state directory.
const INDEX_FILE: &str = "sessions.json";

/// Temporary file the index is written to before the atomic rename.
const INDEX_TMP_FILE: &str = "sessions.json.tmp";

/// Held while the index is read and replaced, across processes.
const LOCK_FILE: &str = "sessions.lock";

/// Lexical normalization: collapse `.` and `..` and redundant separators
/// without touching the filesystem (the Deno implementation used `resolve()`,
/// which is likewise purely lexical). Symlinks are deliberately NOT resolved —
/// the user's chosen path is the identity of the Workspace.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Never climb above the root: `/..` is `/`.
                if !out.pop() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(Component::CurDir.as_os_str());
    }
    out
}

/// Workspaces EHT has open, keyed by normalized absolute path (CONTEXT.md).
#[derive(Debug)]
pub struct WorkspaceStore {
    workspaces: Mutex<Vec<Workspace>>,
}

impl Default for WorkspaceStore {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            workspaces: Mutex::new(Vec::new()),
        }
    }

    /// Open (or return the already-open) Workspace for an absolute path.
    ///
    /// # Errors
    ///
    /// Returns an error when `path` is not absolute.
    pub fn open(&self, path: &str) -> Result<Workspace> {
        let raw = Path::new(path);
        if !raw.is_absolute() {
            bail!("Workspace path must be absolute, got: \"{path}\"");
        }
        let key = normalize(raw);
        let mut workspaces = self
            .workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = workspaces.iter().find(|w| w.path == key) {
            return Ok(existing.clone());
        }
        let workspace = Workspace { path: key };
        workspaces.push(workspace.clone());
        Ok(workspace)
    }

    /// The opened Workspace for an absolute path, or `None`.
    #[must_use]
    pub fn get(&self, path: &Path) -> Option<Workspace> {
        if !path.is_absolute() {
            return None;
        }
        let key = normalize(path);
        self.workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|w| w.path == key)
            .cloned()
    }

    /// Paths of every open Workspace, in the order they were opened.
    #[must_use]
    pub fn paths(&self) -> Vec<String> {
        self.workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|w| w.path.display().to_string())
            .collect()
    }
}

/// Sessions across workspaces. Status lives in memory plus an on-disk index at
/// `sessions.json` under the workspace's state directory so a restart rehydrates the sidebar. jcode's
/// native session store remains the source of conversation content (ADR-0001).
///
/// The list is insertion-ordered: the sidebar shows sessions in the order they
/// appeared, and the persisted index keeps that order too.
#[derive(Debug)]
pub struct SessionStore {
    state_root: PathBuf,
    sessions: Mutex<Vec<Session>>,
}

impl SessionStore {
    /// An empty store persisting under `state_root`.
    #[must_use]
    pub fn new(state_root: PathBuf) -> Self {
        Self {
            state_root,
            sessions: Mutex::new(Vec::new()),
        }
    }

    /// Create a Session bound for life to `provider` (ADR-0002) and persist the
    /// workspace index.
    ///
    /// # Errors
    ///
    /// Returns an error when the index cannot be written.
    pub fn create(
        &self,
        provider: &str,
        workspace: &Workspace,
        native_ref: &str,
    ) -> Result<Session> {
        let session = Session {
            id: uuid::Uuid::new_v4().to_string(),
            provider: ProviderId::from(provider),
            workspace: workspace.clone(),
            status: SessionStatus::Idle,
            native_ref: native_ref.to_owned(),
            // Same shape as the previous `toISOString()` index entries.
            created_at: chrono::Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            model: None,
            fast_mode: false,
            reasoning_effort: None,
            model_effort: None,
            effort_sent: false,
            unsent: Some(true),
            runtime_model: None,
        };
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            sessions.push(session.clone());
            self.persist(sessions.as_slice(), workspace)?;
        }
        Ok(session)
    }

    /// Current Session (the sidebar's state source), or `None` for unknown ids.
    #[must_use]
    pub fn get(&self, session_id: &str) -> Option<Session> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|s| s.id == session_id)
            .cloned()
    }

    /// All known Sessions across workspaces (sidebar listing).
    #[must_use]
    pub fn list(&self) -> Vec<Session> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Advance a Session's sidebar status (CONTEXT.md Session Status).
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub fn set_status(&self, session_id: &str, status: SessionStatus) -> Result<Session> {
        tracing::debug!(session_id, ?status, "session status change");
        self.mutate(session_id, |session| session.status = status)
    }

    /// Record the native jcode session id used with SDK `attach_session`.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub fn set_native_ref(&self, session_id: &str, native_ref: &str) -> Result<Session> {
        let native_ref = native_ref.to_owned();
        self.mutate(session_id, move |session| {
            // Another native session holds none of the old one's overrides.
            session.effort_sent &= session.native_ref == native_ref;
            session.native_ref = native_ref;
        })
    }

    /// Record whether the native session still lacks a prompt.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub fn set_unsent(&self, session_id: &str, unsent: bool) -> Result<Session> {
        self.mutate(session_id, move |session| session.unsent = Some(unsent))
    }

    /// Set the model id for the next turn; `None` leaves SDK session defaults.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub fn set_model(&self, session_id: &str, model: Option<String>) -> Result<Session> {
        self.mutate(session_id, move |session| session.model = model)
    }
    /// Choose a model by its spec. A spec with an effort is a newer choice
    /// than an earlier `/effort`.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub(crate) fn set_model_spec(&self, session_id: &str, spec: ModelSpec) -> Result<Session> {
        self.mutate(session_id, move |session| {
            session.model = Some(spec.model);
            session.model_effort = spec.effort;
            if spec.effort.is_some() {
                session.reasoning_effort = None;
            }
        })
    }

    /// Record the effort of the model spec in use.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub(crate) fn set_model_effort(
        &self,
        session_id: &str,
        effort: Option<ReasoningEffort>,
    ) -> Result<Session> {
        self.mutate(session_id, move |session| session.model_effort = effort)
    }

    /// Record whether the native session holds an effort override.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub fn set_effort_sent(&self, session_id: &str, sent: bool) -> Result<Session> {
        self.mutate(session_id, move |session| session.effort_sent = sent)
    }

    /// Remember the runtime's model of a Session without one of its own.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub fn set_runtime_model(&self, session_id: &str, model: String) -> Result<Session> {
        self.mutate(session_id, move |session| {
            session.runtime_model = Some(model);
        })
    }

    /// Persist Fast-mode and reasoning-effort preferences atomically.
    ///
    /// The app layer rejects Fast mode when called through the SDK; this
    /// storage method preserves existing session-index fields.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown id, or when the index cannot be written.
    pub fn set_run_options(
        &self,
        session_id: &str,
        fast_mode: bool,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<Session> {
        self.mutate(session_id, move |session| {
            session.fast_mode = fast_mode;
            session.reasoning_effort = reasoning_effort;
        })
    }

    /// Rehydrate a workspace's sessions from EHT's own index file
    /// (`sessions.json` in its state directory) and merge them into the store. A
    /// workspace with no index yet yields an empty vec.
    ///
    /// # Errors
    ///
    /// Returns `Corrupt session index: <path>` when the file is not a JSON
    /// array of Session records, or when an entry's `workspace.path` is
    /// relative or belongs to a different Workspace — a crafted index pointing
    /// elsewhere would make the next persist write outside the workspace.
    pub fn load(&self, workspace: &Workspace) -> Result<Vec<Session>> {
        let loaded = self.read_index(workspace)?;
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        for session in &loaded {
            if let Some(slot) = sessions.iter_mut().find(|s| s.id == session.id) {
                *slot = session.clone();
            } else {
                sessions.push(session.clone());
            }
        }
        tracing::debug!(count = loaded.len(), "session index loaded");
        Ok(loaded)
    }

    /// The index of `workspace` as it is on disk, checked as [`Self::load`]
    /// describes.
    fn read_index(&self, workspace: &Workspace) -> Result<Vec<Session>> {
        let file = self.state_dir(workspace).join(INDEX_FILE);
        let raw = match std::fs::read_to_string(&file) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(anyhow::Error::new(err)
                    .context(format!("reading session index: {}", file.display())));
            }
        };
        let corrupt = || anyhow!("Corrupt session index: {}", file.display());
        let mut entries: Vec<serde_json::Value> =
            serde_json::from_str(&raw).map_err(|_| corrupt())?;
        // An index written before `effortSent` says nothing about it: a
        // stored effort was sent with every turn, so a Session that had a
        // prompt holds it.
        for entry in entries.iter_mut().filter_map(|e| e.as_object_mut()) {
            let held = !entry.contains_key("effortSent")
                && entry.get("reasoningEffort").is_some_and(|e| !e.is_null())
                && entry.get("unsent") != Some(&serde_json::Value::Bool(true));
            if held {
                entry.insert("effortSent".into(), true.into());
            }
        }
        let loaded: Vec<Session> = serde_json::from_value(entries.into()).map_err(|_| corrupt())?;
        let expected = normalize(&workspace.path);
        for session in &loaded {
            if !session.workspace.path.is_absolute()
                || normalize(&session.workspace.path) != expected
            {
                return Err(corrupt());
            }
        }
        Ok(loaded)
    }

    /// Waits until no other process reads and replaces the index of
    /// `workspace`; the lock ends when the file is dropped.
    pub(crate) fn lock(&self, workspace: &Workspace) -> std::io::Result<std::fs::File> {
        let dir = self.state_dir(workspace);
        std::fs::create_dir_all(&dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))?;
        file.lock()?;
        Ok(file)
    }

    /// Adds to the index on disk those of `found` whose native session it does
    /// not list, and returns how many. A found id that is in `taken` is
    /// replaced. The caller holds [`Self::lock`], so this must not take the
    /// store's mutex: saving takes the two in the other order.
    pub(crate) fn merge_locked(
        &self,
        workspace: &Workspace,
        found: Vec<Session>,
        taken: HashSet<String>,
    ) -> Result<usize> {
        let mut entries = self.read_index(workspace)?;
        let mut ids = taken;
        ids.extend(entries.iter().map(|s| s.id.clone()));
        let mut natives: HashSet<String> = entries.iter().map(|s| s.native_ref.clone()).collect();
        let before = entries.len();
        for mut session in found {
            if !natives.insert(session.native_ref.clone()) {
                continue;
            }
            if !ids.insert(session.id.clone()) {
                session.id = uuid::Uuid::new_v4().to_string();
            }
            entries.push(session);
        }
        let added = entries.len() - before;
        if added > 0 {
            entries.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            self.write_index(workspace, &entries.iter().collect::<Vec<_>>())?;
        }
        Ok(added)
    }

    /// Apply `edit` to the stored Session and persist its workspace index.
    fn mutate<F>(&self, session_id: &str, edit: F) -> Result<Session>
    where
        F: FnOnce(&mut Session),
    {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let index = sessions
            .iter()
            .position(|s| s.id == session_id)
            .ok_or_else(|| anyhow!("Unknown session: {session_id}"))?;
        let original = sessions[index].clone();
        edit(&mut sessions[index]);
        let session = sessions[index].clone();
        if let Err(error) = self.persist(sessions.as_slice(), &session.workspace) {
            sessions[index] = original;
            return Err(error);
        }
        Ok(session)
    }
    /// Write EHT's own index for one workspace: pointers only (id, provider,
    /// status, native ref, model, run options), never session content — ADR-0001 intact.
    ///
    /// Entries that only the file knows, which another process added, are
    /// kept: EHT never removes a Session.
    fn persist(&self, sessions: &[Session], workspace: &Workspace) -> Result<()> {
        // Without locks, as on some network file systems, saving still works.
        let _lock = self.lock(workspace).ok();
        let mut entries: Vec<&Session> = sessions
            .iter()
            .filter(|s| s.workspace.path == workspace.path)
            .collect();
        let stored = self.read_index(workspace).unwrap_or_default();
        let others: Vec<&Session> = stored
            .iter()
            .filter(|other| {
                entries.iter().all(|s| {
                    s.id != other.id
                        && (s.native_ref.is_empty() || s.native_ref != other.native_ref)
                })
            })
            .collect();
        entries.extend(others);
        self.write_index(workspace, &entries)
    }

    /// A torn write would make `load` fail with `Corrupt session index` forever,
    /// so the bytes land in a temp file that is renamed over the target.
    fn write_index(&self, workspace: &Workspace, entries: &[&Session]) -> Result<()> {
        let dir = self.state_dir(workspace);
        std::fs::create_dir_all(&dir).map_err(|e| anyhow!("creating {}: {e}", dir.display()))?;
        let json = serde_json::to_string_pretty(entries)?;
        let tmp = dir.join(INDEX_TMP_FILE);
        let file = dir.join(INDEX_FILE);
        std::fs::write(&tmp, json).map_err(|e| anyhow!("writing {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &file).map_err(|e| anyhow!("replacing {}: {e}", file.display()))?;
        Ok(())
    }

    pub(crate) fn state_dir(&self, workspace: &Workspace) -> PathBuf {
        crate::dirs::workspace_state_dir(&self.state_root, &workspace.path)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn workspace_of(dir: &tempfile::TempDir) -> Workspace {
        let store = WorkspaceStore::new();
        store.open(&dir.path().display().to_string()).unwrap()
    }

    fn new_store() -> SessionStore {
        SessionStore::new(crate::dirs::test_state_root())
    }

    fn state_of(workspace: &Workspace) -> PathBuf {
        crate::dirs::workspace_state_dir(&crate::dirs::test_state_root(), &workspace.path)
    }

    fn write_index(workspace: &Workspace, content: &str) {
        let dir = state_of(workspace);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(INDEX_FILE), content).unwrap();
    }

    #[test]
    fn open_rejects_relative_paths_with_the_documented_message() {
        let store = WorkspaceStore::new();
        let err = store.open("relative/dir").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Workspace path must be absolute, got: \"relative/dir\""
        );
        assert!(store.get(Path::new("relative/dir")).is_none());
    }

    #[test]
    fn open_memoizes_by_normalized_path() {
        let store = WorkspaceStore::new();
        let a = store.open("/tmp/eht/./project").unwrap();
        let b = store.open("/tmp/eht/other/../project").unwrap();
        assert_eq!(a.path, PathBuf::from("/tmp/eht/project"));
        assert_eq!(a, b);
        assert_eq!(store.paths(), vec!["/tmp/eht/project".to_owned()]);
        assert_eq!(store.get(Path::new("/tmp/eht/project")), Some(a));
    }

    #[test]
    fn index_round_trips_through_a_fresh_store() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_of(&dir);
        let store = new_store();
        let one = store.create("claude", &workspace, "native-1").unwrap();
        let two = store.create("openai", &workspace, "").unwrap();
        store.set_model(&two.id, Some("gpt-5".to_owned())).unwrap();
        let expected = store.list();

        let reloaded = new_store();
        let loaded = reloaded.load(&workspace).unwrap();
        assert_eq!(loaded, expected);
        assert_eq!(reloaded.get(&one.id).unwrap(), one);
        assert_eq!(
            reloaded.get(&two.id).unwrap().model,
            Some("gpt-5".to_owned())
        );
        // No torn temp file survives an atomic write.
        assert!(!state_of(&workspace).join(INDEX_TMP_FILE).exists());
        assert!(!workspace.path.join(".eht").exists());
    }

    #[test]
    fn status_change_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_of(&dir);
        let store = new_store();
        let session = store.create("claude", &workspace, "n").unwrap();
        store
            .set_status(&session.id, SessionStatus::WaitingForInput)
            .unwrap();
        store.set_native_ref(&session.id, "jcode-42").unwrap();

        let reloaded = new_store();
        let loaded = reloaded.load(&workspace).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].status, SessionStatus::WaitingForInput);
        assert_eq!(loaded[0].native_ref, "jcode-42");
    }

    #[test]
    fn failed_persist_rolls_back_run_options_and_keeps_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_of(&dir);
        let store = new_store();
        let session = store.create("openai", &workspace, "").unwrap();
        store
            .set_model(&session.id, Some("gpt-5".to_owned()))
            .unwrap();
        let index = state_of(&workspace).join(INDEX_FILE);
        let before = std::fs::read_to_string(&index).unwrap();

        let tmp = state_of(&workspace).join(INDEX_TMP_FILE);
        std::fs::create_dir(&tmp).unwrap();
        assert!(
            store
                .set_run_options(&session.id, true, Some(ReasoningEffort::High))
                .is_err()
        );

        let current = store.get(&session.id).unwrap();
        assert!(!current.fast_mode);
        assert_eq!(current.reasoning_effort, None);
        assert_eq!(current.model.as_deref(), Some("gpt-5"));
        assert_eq!(std::fs::read_to_string(index).unwrap(), before);
        std::fs::remove_dir(tmp).unwrap();
    }

    #[test]
    fn an_index_from_before_model_efforts_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_of(&dir);
        write_index(
            &workspace,
            &format!(
                "[{{\"id\":\"a\",\"provider\":\"claude\",\"workspace\":{{\"path\":\"{}\"}},\
                  \"status\":\"idle\",\"nativeRef\":\"n\",\"createdAt\":\"now\",\
                  \"model\":\"llama3:8b\",\"reasoningEffort\":\"high\"}}]",
                workspace.path.display()
            ),
        );
        let loaded = new_store().load(&workspace).unwrap();
        assert_eq!(loaded[0].model.as_deref(), Some("llama3:8b"));
        assert_eq!(loaded[0].reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(loaded[0].model_effort, None);
    }

    #[test]
    fn mutators_reject_unknown_ids() {
        let store = new_store();
        assert_eq!(
            store
                .set_status("nope", SessionStatus::Running)
                .unwrap_err()
                .to_string(),
            "Unknown session: nope"
        );
        assert!(store.set_native_ref("nope", "x").is_err());
        assert!(store.set_model("nope", None).is_err());
        assert!(store.get("nope").is_none());
    }

    #[test]
    fn load_without_an_index_yields_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_of(&dir);
        let loaded = new_store().load(&workspace).unwrap();
        assert_eq!(loaded, Vec::<Session>::new());
    }

    #[test]
    fn load_rejects_unexpected_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_of(&dir);
        let expected = format!(
            "Corrupt session index: {}",
            state_of(&workspace).join(INDEX_FILE).display()
        );
        let bad_status = format!(
            "[{{\"id\":\"a\",\"provider\":\"claude\",\"workspace\":{{\"path\":\"{}\"}},\
              \"status\":\"sleeping\",\"nativeRef\":\"\",\"createdAt\":\"now\"}}]",
            workspace.path.display()
        );
        // Not JSON, not an array, and a structurally invalid entry.
        for content in ["{ not json", "{\"sessions\":[]}", bad_status.as_str()] {
            write_index(&workspace, content);
            assert_eq!(
                new_store().load(&workspace).unwrap_err().to_string(),
                expected,
                "content: {content}"
            );
        }
    }

    #[test]
    fn load_rejects_foreign_and_relative_workspace_paths() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_of(&dir);
        let expected = format!(
            "Corrupt session index: {}",
            state_of(&workspace).join(INDEX_FILE).display()
        );
        for path in ["/somewhere/else", "../escape"] {
            write_index(
                &workspace,
                &format!(
                    "[{{\"id\":\"a\",\"provider\":\"claude\",\"workspace\":{{\"path\":\"{path}\"}},\
                      \"status\":\"idle\",\"nativeRef\":\"\",\"createdAt\":\"now\"}}]"
                ),
            );
            let store = new_store();
            assert_eq!(store.load(&workspace).unwrap_err().to_string(), expected);
            // A rejected index must not leak entries into the store.
            assert_eq!(store.list(), Vec::<Session>::new());
        }
    }

    #[test]
    fn persist_only_covers_the_written_workspace() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let store = new_store();
        let ws_one = workspace_of(&one);
        let ws_two = workspace_of(&two);
        let a = store.create("claude", &ws_one, "").unwrap();
        let b = store.create("claude", &ws_two, "").unwrap();

        let loaded_one = new_store().load(&ws_one).unwrap();
        assert_eq!(loaded_one, vec![a]);
        let loaded_two = new_store().load(&ws_two).unwrap();
        assert_eq!(loaded_two, vec![b]);
    }

    #[test]
    fn created_at_is_rfc3339_with_milliseconds() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_of(&dir);
        let session = new_store().create("auto", &workspace, "").unwrap();
        // `2026-09-19T12:34:56.789Z` — the shape the previous index used.
        assert_eq!(session.created_at.len(), 24, "{}", session.created_at);
        assert!(session.created_at.ends_with('Z'), "{}", session.created_at);
        assert_eq!(&session.created_at[19..20], ".");
    }

    #[test]
    fn an_index_without_effort_sent_takes_a_stored_effort_as_sent() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace {
            path: dir.path().to_path_buf(),
        };
        let store = SessionStore::new(dir.path().join("state"));
        let entry = |id: &str, extra: &str| {
            format!(
                r#"{{"id":"{id}","provider":"auto","workspace":{{"path":{path}}},"status":"idle","nativeRef":"n-{id}","createdAt":"2026-12-19T00:00:00.000Z"{extra}}}"#,
                path = serde_json::json!(workspace.path)
            )
        };
        let index = [
            entry("sent", r#","reasoningEffort":"high","unsent":false"#),
            entry("older", r#","reasoningEffort":"high""#),
            entry("unused", r#","reasoningEffort":"high","unsent":true"#),
            entry("plain", r#","reasoningEffort":null"#),
            entry("new", r#","reasoningEffort":"high","effortSent":false"#),
        ]
        .join(",");
        let state = store.state_dir(&workspace);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join(INDEX_FILE), format!("[{index}]")).unwrap();
        let held: Vec<_> = store
            .load(&workspace)
            .unwrap()
            .iter()
            .map(|session| session.effort_sent)
            .collect();
        assert_eq!(held, [true, true, false, false, false]);
        // Another native session holds no override; the same one still does.
        assert!(store.set_native_ref("sent", "n-sent").unwrap().effort_sent);
        assert!(!store.set_native_ref("sent", "fresh").unwrap().effort_sent);
    }
}
