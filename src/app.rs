//! EHT orchestrator — the single object the Tauri layer drives.
//!
//! ADR-0011 collapsed the old per-Provider `AdapterHost` fan-out into one
//! backend: every turn is a fresh `jcode run --ndjson` child process. There is
//! no host lifecycle, no capability negotiation and no crash isolation layer
//! left to own — a child that dies simply ends its turn.
//!
//! What the orchestrator still owns, unchanged from the Deno shell:
//!
//! - ADR-0001/0002: Sessions are bound for life to the Provider chosen at
//!   creation and resume through jcode's own on-disk session file
//!   (`--resume <native_ref>`).
//! - ADR-0004: Plan Mode is a per-Session toggle echoed to the UI as
//!   `plan.mode`.
//! - ADR-0012: EHT's three tools reach the model as stdio MCP. One
//!   [`ToolBridge`] lives for the whole app run; jcode children find it
//!   through `EHT_TOOL_SOCKET`.
//!
//! Vocabulary follows CONTEXT.md.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};

use anyhow::{Result, bail};
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::event::StreamChunk;
use crate::jcode::{self, JcodeRun, RunHandle};
use crate::plan_mode::{self, PlanDecision, PlanModeResult};
use crate::session::{SessionStore, WorkspaceStore};
use crate::tool_bridge::{self, ToolBridge};
use crate::tools::{self, EhtTool, Question};
use crate::types::{
    AUTO_PROVIDER, CapabilityFlags, GridBlock, JCODE_CAPABILITIES, ProviderId, ReasoningEffort,
    Session, SessionStatus, VisibilityCategory, VisibilityMode, VisibilitySettings, Workspace,
};

/// `eht.session.created`, created once against the global meter provider.
static SESSIONS_CREATED: LazyLock<Counter<u64>> = LazyLock::new(|| {
    opentelemetry::global::meter("eht")
        .u64_counter("eht.session.created")
        .with_description("Sessions created")
        .build()
});

/// Push channel to the webview. The Tauri layer wraps every call in one
/// `"eht://event"` emit; unit tests record the pairs.
pub trait EventSink: Send + Sync {
    /// Deliver one UI event. Names and payload shapes are frozen — `ui/app.js`
    /// switches on them.
    fn emit(&self, event: &str, payload: Value);
}

/// One row of the Provider picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderView {
    pub id: ProviderId,
    pub display_name: String,
    /// jcode's own words for why the Provider is (un)usable.
    pub status: String,
    pub available: bool,
    pub capabilities: CapabilityFlags,
    /// Copyable `jcode login` line for this Provider; empty for `auto`, which
    /// delegates the choice to jcode and cannot be logged into directly.
    pub login_command: String,
}

/// Sidebar shape of one Session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub id: String,
    pub provider: ProviderId,
    pub status: SessionStatus,
    pub native_ref: String,
    pub created_at: String,
    pub workspace: Workspace,
    pub model: Option<String>,
    pub fast_mode: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub capabilities: CapabilityFlags,
}
impl From<Session> for SessionView {
    fn from(s: Session) -> Self {
        Self {
            id: s.id,
            provider: s.provider,
            status: s.status,
            native_ref: s.native_ref,
            created_at: s.created_at,
            workspace: s.workspace,
            model: s.model,
            fast_mode: s.fast_mode,
            reasoning_effort: s.reasoning_effort,
            capabilities: JCODE_CAPABILITIES,
        }
    }
}

/// One `eht_question` awaiting the user's answer through the UI.
struct PendingQuestion {
    request_id: String,
    session_id: String,
    session_ref: String,
    question: String,
    options: Option<Vec<String>>,
    /// The bridge thread parked in `recv()`; `Err` rejects the tool call.
    answer: Sender<Result<String, String>>,
}

/// One live turn. The generation counter makes a late terminal chunk from an
/// interrupted turn harmless: only the turn still registered may transition
/// the Session, so a turn can never settle twice.
struct ActiveRun {
    turn: u64,
    handle: RunHandle,
}

/// State shared between the public API and the tool-bridge handler threads.
/// The handlers are built before the [`ToolBridge`] exists, so they capture
/// this instead of the [`EhtApp`] that owns the bridge (no reference cycle).
struct Inner {
    sink: Arc<dyn EventSink>,
    /// Set once the bridge is listening; every turn passes it to the child.
    socket: OnceLock<PathBuf>,
    /// Both stores are internally synchronized (`&self` methods), so they are
    /// held directly rather than behind another mutex.
    sessions: SessionStore,
    workspaces: WorkspaceStore,
    pending: Mutex<HashMap<String, PendingQuestion>>,
    runs: Mutex<HashMap<String, ActiveRun>>,
    /// Plan Mode toggle per Session id; read when the next turn's argv is built.
    plan_modes: Mutex<HashMap<String, bool>>,
    visibility: Mutex<VisibilitySettings>,
    turn_seq: AtomicU64,
}

/// Locks a mutex, adopting the guarded value when a previous holder panicked.
/// EHT's invariants live in the stores' own files, so a poisoned in-memory map
/// is still the best available state — failing every later call is worse.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Rejects the empty/blank arguments the Deno shell rejected at the binding
/// boundary; Tauri hands through whatever the webview sent.
fn require_arg<'a>(name: &str, value: &'a str) -> Result<&'a str> {
    if value.trim().is_empty() {
        bail!("{name}: argument must be a non-empty string");
    }
    Ok(value)
}

impl Inner {
    fn emit_sessions(&self) {
        let views: Vec<SessionView> = self
            .sessions
            .list()
            .into_iter()
            .map(SessionView::from)
            .collect();
        let sessions = serde_json::to_value(views).unwrap_or_else(|_| Value::Array(Vec::new()));
        self.sink.emit("sessions", json!({ "sessions": sessions }));
    }

    /// Applies a status change and refreshes the sidebar. An unknown id is a
    /// stale event from a turn whose Session was already removed — ignore it.
    fn set_status(&self, session_id: &str, status: SessionStatus) -> Result<()> {
        if self.sessions.get(session_id).is_none() {
            return Ok(());
        }
        self.sessions.set_status(session_id, status)?;
        self.emit_sessions();
        Ok(())
    }

    /// ADR-0012: an MCP `tools/call` carries no session, so an unattributed
    /// call is attributed to the only Session mid-turn. Zero or several active
    /// Sessions make attribution a guess, so the call is refused instead.
    fn sole_active_session(&self) -> Result<Session, String> {
        let mut active = self.sessions.list().into_iter().filter(|s| {
            matches!(
                s.status,
                SessionStatus::Running | SessionStatus::WaitingForInput
            )
        });
        let Some(first) = active.next() else {
            return Err("eht tool call: no active session to attribute this call to".to_string());
        };
        let Some(_) = active.next() else {
            return Ok(first);
        };
        Err(format!(
            "eht tool call: {} active sessions; cannot attribute this call",
            2 + active.count()
        ))
    }

    fn sole_active_session_ref(&self) -> Result<String, String> {
        self.sole_active_session().map(|session| session.native_ref)
    }

    /// Attribution for the tools whose callback has no error channel
    /// (`eht_html`, `eht_plan`). Their output is still rendered — exactly as
    /// the Deno shell did with an `undefined` sessionRef — because dropping
    /// model output on the floor is worse than an unkeyed panel.
    fn attribution(&self) -> Value {
        self.sole_active_session_ref()
            .map_or(Value::Null, Value::String)
    }

    /// Blocks the calling bridge thread until the user answers, or until
    /// [`EhtApp::shutdown`] rejects the question.
    fn ask_question(&self, q: Question) -> Result<String, String> {
        // Unlike eht_html, a question that cannot be attributed can never be
        // answered: nothing would flip back out of WaitingForInput.
        let session = self.sole_active_session()?;
        let session_id = session.id.clone();
        let session_ref = session.native_ref.clone();
        let request_id = uuid::Uuid::new_v4().to_string();
        let (answer_tx, answer_rx) = std::sync::mpsc::channel();

        self.set_status(&session_id, SessionStatus::WaitingForInput)
            .map_err(|error| error.to_string())?;
        let payload = question_payload(
            &request_id,
            &session_id,
            &session_ref,
            &q.question,
            q.options.as_ref(),
        );
        lock(&self.pending).insert(
            request_id.clone(),
            PendingQuestion {
                request_id,
                session_id,
                session_ref,
                question: q.question,
                options: q.options,
                answer: answer_tx,
            },
        );
        self.sink.emit("tool.question", payload);

        // No lock is held here: the user may take minutes.
        answer_rx.recv().map_err(|_| {
            "eht_question: the app stopped before the question was answered".to_string()
        })?
    }

    fn reject_pending_question(&self, pending: &PendingQuestion) {
        let _ = pending
            .answer
            .send(Err("eht_question: cancelled".to_string()));
        self.sink.emit(
            "tool.question.cancelled",
            json!({
                "requestId": pending.request_id,
                "sessionId": pending.session_id,
                "sessionRef": pending.session_ref,
            }),
        );
    }

    fn cancel_question(&self, request_id: &str, status: SessionStatus) -> bool {
        let pending = lock(&self.pending).remove(request_id);
        let Some(pending) = pending else {
            return false;
        };
        if let Some(session) = self.sessions.get(&pending.session_id)
            && session.status == SessionStatus::WaitingForInput
        {
            let _ = self.set_status(&pending.session_id, status);
        }
        self.reject_pending_question(&pending);
        true
    }

    fn cancel_questions_for_session(&self, session_id: &str, status: SessionStatus) -> usize {
        let pending: Vec<PendingQuestion> = {
            let mut questions = lock(&self.pending);
            let request_ids: Vec<String> = questions
                .iter()
                .filter(|(_, question)| question.session_id == session_id)
                .map(|(request_id, _)| request_id.clone())
                .collect();
            request_ids
                .into_iter()
                .filter_map(|request_id| questions.remove(&request_id))
                .collect()
        };
        if pending.is_empty() {
            return 0;
        }
        if let Some(session) = self.sessions.get(session_id)
            && session.status == SessionStatus::WaitingForInput
        {
            let _ = self.set_status(session_id, status);
        }
        let count = pending.len();
        for question in pending {
            self.reject_pending_question(&question);
        }
        count
    }

    /// Consumes one turn's chunks. `turn` guards every transition so an
    /// interrupted turn cannot settle the Session a second time.
    fn pump(&self, session_id: &str, turn: u64, chunks: &Receiver<StreamChunk>) {
        let mut native_ref = self
            .sessions
            .get(session_id)
            .map_or_else(String::new, |s| s.native_ref);
        let mut settled = false;
        let mut emitted_user_output = false;

        for chunk in chunks {
            if !self.is_current_turn(session_id, turn) {
                break;
            }
            match chunk {
                StreamChunk::Session(id) => {
                    if id != native_ref {
                        match self.sessions.set_native_ref(session_id, &id) {
                            Ok(_) => {
                                native_ref = id;
                                self.emit_sessions();
                            }
                            Err(error) => {
                                tracing::error!(%error, "could not persist the jcode session reference");
                                settled = self.fail_turn(
                                    session_id,
                                    turn,
                                    &native_ref,
                                    &format!(
                                        "could not persist the jcode session reference: {error}"
                                    ),
                                );
                                break;
                            }
                        }
                    }
                }
                StreamChunk::Delta { category, text } => {
                    emitted_user_output |= category == VisibilityCategory::UserOutput;
                    self.sink.emit(
                        "stream",
                        json!({
                            "sessionRef": native_ref,
                            "category": category,
                            "text": text,
                        }),
                    );
                }
                StreamChunk::Done(text) => {
                    // `done` repeats the full turn text the deltas already
                    // streamed. A provider may omit deltas, though, so expose
                    // the authoritative text once in that case.
                    if !emitted_user_output && !text.is_empty() {
                        self.sink.emit(
                            "stream",
                            json!({
                                "sessionRef": native_ref,
                                "category": VisibilityCategory::UserOutput,
                                "text": text,
                            }),
                        );
                    }
                    match self.finish_turn(session_id, turn, SessionStatus::Idle) {
                        Ok(done) => settled = done,
                        Err(error) => {
                            tracing::error!(%error, "could not persist the terminal Session status");
                            self.emit_stream_error(
                                &native_ref,
                                format!("could not persist the terminal Session status: {error}"),
                            );
                            settled = true;
                        }
                    }
                    break;
                }
                StreamChunk::Error(message) => {
                    self.emit_stream_error(&native_ref, message);
                    match self.finish_turn(session_id, turn, SessionStatus::Error) {
                        Ok(done) => settled = done,
                        Err(error) => {
                            tracing::error!(%error, "could not persist the terminal Session status");
                            self.emit_stream_error(
                                &native_ref,
                                format!("could not persist the terminal Session status: {error}"),
                            );
                            settled = true;
                        }
                    }
                    break;
                }
            }
        }

        if !settled {
            // The child exited without a terminal chunk (killed, crashed).
            // `finish_turn` is a no-op when `interrupt` already settled it.
            if let Err(error) = self.finish_turn(session_id, turn, SessionStatus::Idle) {
                tracing::error!(%error, "could not persist the terminal Session status");
                self.emit_stream_error(
                    &native_ref,
                    format!("could not persist the terminal Session status: {error}"),
                );
            }
        }
    }

    fn emit_stream_error(&self, session_ref: &str, message: impl Into<String>) {
        self.sink.emit(
            "stream",
            json!({
                "sessionRef": session_ref,
                "category": VisibilityCategory::UserOutput,
                "text": message.into(),
            }),
        );
    }

    fn is_current_turn(&self, session_id: &str, turn: u64) -> bool {
        lock(&self.runs)
            .get(session_id)
            .is_some_and(|r| r.turn == turn)
    }

    /// Retires `turn` and applies its terminal status. Returns false when the
    /// turn was already retired (interrupt, or a second terminal chunk).
    fn retire_run(&self, session_id: &str, turn: u64) -> Option<ActiveRun> {
        let mut runs = lock(&self.runs);
        if runs.get(session_id).is_none_or(|run| run.turn != turn) {
            return None;
        }
        runs.remove(session_id)
    }

    fn fail_turn(&self, session_id: &str, turn: u64, session_ref: &str, message: &str) -> bool {
        let Some(active) = self.retire_run(session_id, turn) else {
            return false;
        };
        active.handle.cancel();
        self.emit_stream_error(session_ref, message);
        if let Err(error) = self.set_status(session_id, SessionStatus::Error) {
            self.emit_stream_error(
                session_ref,
                format!("{message}; could not persist the terminal Session status: {error}"),
            );
        }
        true
    }

    fn finish_turn(&self, session_id: &str, turn: u64, status: SessionStatus) -> Result<bool> {
        if self.retire_run(session_id, turn).is_none() {
            return Ok(false);
        }
        self.set_status(session_id, status)?;
        Ok(true)
    }
}

/// `tool.question` payload; `options` is omitted (not null) when absent, as
/// the Deno shell's `undefined` field was.
fn question_payload(
    request_id: &str,
    session_id: &str,
    session_ref: &str,
    question: &str,
    options: Option<&Vec<String>>,
) -> Value {
    let mut payload = Map::new();
    payload.insert("requestId".to_string(), json!(request_id));
    payload.insert("sessionId".to_string(), json!(session_id));
    payload.insert("sessionRef".to_string(), json!(session_ref));
    payload.insert("question".to_string(), json!(question));
    if let Some(options) = options {
        payload.insert("options".to_string(), json!(options));
    }
    Value::Object(payload)
}

/// The EHT orchestrator. Cloneable only behind an `Arc`; every method takes
/// `&self` and is safe to call from any thread.
pub struct EhtApp {
    inner: Arc<Inner>,
    /// Lives for the app's lifetime: `Drop` unlinks the socket, and jcode
    /// children resolve it from `EHT_TOOL_SOCKET`. `None` only in unit tests,
    /// which exercise the tool handlers without a child process.
    _bridge: Option<ToolBridge>,
}

/// The Tauri layer shares one app across every command thread and the bridge
/// handler threads, so this must hold.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EhtApp>();
};

impl EhtApp {
    /// Verifies the jcode CLI, registers the MCP bridge in jcode's own home
    /// and starts the tool bridge that serves EHT's three tools.
    ///
    /// # Errors
    ///
    /// Returns an error when the jcode home cannot be resolved, the `jcode`
    /// binary is missing or older than the 0.84.0 floor, the `mcp.json`
    /// registration cannot be written, or the tool-bridge socket cannot be
    /// bound.
    pub fn new(sink: Arc<dyn EventSink>) -> Result<Self> {
        jcode::check_version()?;
        ToolBridge::ensure_registration(&jcode::home()?)?;

        let inner = Arc::new(Inner::new(sink));
        let cancellation = Arc::clone(&inner);
        let bridge = ToolBridge::start_with_cancel(
            build_tools(&inner),
            Arc::new(move |request_id| {
                cancellation.cancel_question(&request_id, SessionStatus::Running);
            }),
        )?;
        // OnceLock: the socket path is fixed for the app's lifetime.
        let _ = inner.socket.set(bridge.socket_path().to_path_buf());
        Ok(Self {
            inner,
            _bridge: Some(bridge),
        })
    }

    /// Provider picker rows: `auto` first, then the Providers jcode reports as
    /// authenticated, then the rest. Capabilities are the fixed jcode set
    /// (ADR-0011).
    #[must_use]
    pub fn list_providers(&self) -> Vec<ProviderView> {
        let statuses = match jcode::auth_status() {
            Ok(statuses) => statuses,
            // A jcode that cannot be reached must not render an empty picker:
            // the user needs to see *why* nothing is selectable.
            Err(err) => {
                return vec![ProviderView {
                    id: AUTO_PROVIDER.to_string(),
                    display_name: "Auto".to_string(),
                    status: err.to_string(),
                    available: false,
                    capabilities: JCODE_CAPABILITIES,
                    login_command: String::new(),
                }];
            }
        };

        let any_available = statuses.iter().any(|p| p.available);
        let mut views = vec![ProviderView {
            id: AUTO_PROVIDER.to_string(),
            display_name: "Auto".to_string(),
            status: if any_available {
                "jcode picks an authenticated provider".to_string()
            } else {
                "no authenticated provider".to_string()
            },
            available: any_available,
            capabilities: JCODE_CAPABILITIES,
            login_command: String::new(),
        }];
        for wanted in [true, false] {
            views.extend(
                statuses
                    .iter()
                    .filter(|p| p.available == wanted && p.id != AUTO_PROVIDER)
                    .map(|p| ProviderView {
                        id: p.id.clone(),
                        display_name: p.display_name.clone(),
                        status: p.status.clone(),
                        available: p.available,
                        capabilities: JCODE_CAPABILITIES,
                        login_command: format!("{} login {}", jcode::binary(), p.id),
                    }),
            );
        }
        views
    }

    /// Distinct Workspace paths across every known Session, in first-seen order.
    #[must_use]
    pub fn list_workspaces(&self) -> Vec<String> {
        let mut seen = Vec::new();
        for session in self.inner.sessions.list() {
            let path = session.workspace.path.to_string_lossy().into_owned();
            if !seen.contains(&path) {
                seen.push(path);
            }
        }
        seen
    }

    /// Opens a Workspace folder and rehydrates its Session index (ADR-0001),
    /// returning the resolved absolute path.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or non-absolute path, or an unreadable or
    /// corrupt existing `.eht/sessions.json` index.
    #[tracing::instrument(level = "info", skip(self), err(Display))]
    pub fn open_workspace(&self, path: &str) -> Result<String> {
        let path = require_arg("openWorkspace", path)?;
        let workspace = self.inner.workspaces.open(path)?;
        self.inner.sessions.load(&workspace)?;
        self.inner.emit_sessions();
        tracing::info!(
            sessions = self.inner.sessions.list().len(),
            "workspace opened"
        );
        Ok(workspace.path.to_string_lossy().into_owned())
    }

    /// Sidebar Session list.
    #[must_use]
    pub fn list_sessions(&self) -> Vec<SessionView> {
        self.inner
            .sessions
            .list()
            .into_iter()
            .map(SessionView::from)
            .collect()
    }

    /// Creates a Session bound for life to `provider` (ADR-0002). The jcode
    /// session id is minted by the first turn, so `native_ref` starts empty.
    ///
    /// # Errors
    ///
    /// Returns an error for blank arguments, an unknown or unauthenticated
    /// Provider (with the `jcode login` command that fixes it), project-local
    /// `.jcode/mcp.json`, `.mcp.json`, or `.claude/mcp.json` files that shadow
    /// EHT's `eht` MCP server (ADR-0012), or unwritable Session indexes.
    #[tracing::instrument(level = "info", skip(self), err(Display))]
    pub fn create_session(&self, provider: &str, workspace_path: &str) -> Result<SessionView> {
        let provider = require_arg("createSession provider", provider)?;
        let workspace_path = require_arg("createSession workspacePath", workspace_path)?;

        let known = self.list_providers();
        let Some(view) = known.iter().find(|p| p.id == provider) else {
            bail!("createSession: unknown provider \"{provider}\"");
        };
        if !view.available {
            // `auto` carries no login line: jcode, not the user, picks there.
            let fix = if view.login_command.is_empty() {
                String::new()
            } else {
                format!(" Run: {}", view.login_command)
            };
            bail!(
                "createSession: provider \"{provider}\" is not authenticated ({}).{fix}",
                view.status
            );
        }

        let workspace = self.inner.workspaces.open(workspace_path)?;
        // A project-local MCP server also named "eht" would silently replace
        // EHT's tools; fail before any turn can lose them.
        tool_bridge::check_project_config(workspace.as_path())?;
        let session = self.inner.sessions.create(provider, &workspace, "")?;
        self.inner.emit_sessions();
        SESSIONS_CREATED.add(1, &[KeyValue::new("provider", provider.to_string())]);
        tracing::info!(session_id = %session.id, "session created");
        Ok(SessionView::from(session))
    }

    /// ADR-0001 native passthrough: jcode resumes from
    /// `<jcode home>/sessions/<native_ref>.json`, which the next turn requests
    /// with `--resume`. Resuming therefore only has to re-surface the Session.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown Session id.
    #[tracing::instrument(level = "info", skip(self), err(Display))]
    pub fn resume_session(&self, session_id: &str) -> Result<()> {
        let session_id = require_arg("resumeSession", session_id)?;
        self.require_session(session_id)?;
        self.inner.emit_sessions();
        Ok(())
    }

    /// Starts one turn and returns immediately; output arrives as `stream`
    /// and `sessions` events.
    ///
    /// # Errors
    ///
    /// Returns an error for blank arguments, an unknown Session, or a jcode
    /// child that cannot be spawned (missing binary, oversized prompt).
    #[tracing::instrument(
        name = "turn",
        level = "info",
        skip(self, text),
        fields(
            provider = tracing::field::Empty,
            model = tracing::field::Empty,
            turn = tracing::field::Empty,
        ),
        err(level = "warn", Display)
    )]
    pub fn send_prompt(&self, session_id: &str, text: &str) -> Result<()> {
        let span = tracing::Span::current();
        let session_id = require_arg("sendPrompt sessionId", session_id)?;
        let text = require_arg("sendPrompt text", text)?;
        let session = self.require_session(session_id)?;
        span.record("provider", session.provider.as_str());
        span.record("model", session.model.as_deref().unwrap_or(""));
        // A loaded Session may outlive changes to its Workspace. Recheck the
        // project-local MCP files before every turn so EHT's bridge cannot be
        // shadowed after Session creation.
        tool_bridge::check_project_config(&session.workspace.path)?;
        let plan_mode = lock(&self.inner.plan_modes)
            .get(&session.id)
            .copied()
            .unwrap_or(false);
        let run = JcodeRun {
            prompt: text.to_string(),
            cwd: session.workspace.path.clone(),
            provider: (session.provider != AUTO_PROVIDER).then(|| session.provider.clone()),
            model: session.model.clone(),
            resume: (!session.native_ref.is_empty()).then(|| session.native_ref.clone()),
            plan_mode,
            fast_mode: session.fast_mode,
            reasoning_effort: session.reasoning_effort,
            tool_socket: self
                .inner
                .socket
                .get()
                .cloned()
                .unwrap_or_else(PathBuf::new),
        };

        // Keep the check, status transition, spawn and registration under one
        // lock. A second command cannot pass the check while the first turn is
        // being wired, and tool calls can attribute to this Session before the
        // child starts.
        let mut runs = lock(&self.inner.runs);
        if runs.contains_key(&session.id) {
            bail!("Session {} already has a running turn", session.id);
        }
        let turn = self.inner.turn_seq.fetch_add(1, Ordering::Relaxed) + 1;
        span.record("turn", turn);
        self.inner.set_status(&session.id, SessionStatus::Running)?;
        let (handle, chunks) = match jcode::spawn_run(run) {
            Ok(run) => run,
            Err(error) => {
                if let Err(status_error) = self.inner.set_status(&session.id, SessionStatus::Idle) {
                    return Err(error.context(format!(
                        "could not restore the Session to idle after spawn failure: {status_error}"
                    )));
                }
                return Err(error);
            }
        };
        runs.insert(session.id.clone(), ActiveRun { turn, handle });
        drop(runs);

        let inner = Arc::clone(&self.inner);
        let id = session.id.clone();
        let pump_span = span.clone();
        std::thread::spawn(move || pump_span.in_scope(|| inner.pump(&id, turn, &chunks)));
        tracing::info!("turn started");
        Ok(())
    }

    /// Kills the live turn's process group and settles the Session. A Session
    /// that is not mid-turn is left alone.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown Session id.
    #[tracing::instrument(level = "info", skip(self), err(Display))]
    pub fn interrupt(&self, session_id: &str) -> Result<()> {
        let session_id = require_arg("interrupt", session_id)?;
        let session = self.require_session(session_id)?;
        // Drop the map lock before killing: cancel() waits on the child.
        let run = lock(&self.inner.runs).remove(&session.id);
        let cancelled_questions = self
            .inner
            .cancel_questions_for_session(&session.id, SessionStatus::Idle);
        if let Some(run) = run {
            tracing::info!(cancelled_questions, "interrupting running turn");
            run.handle.cancel();
            if cancelled_questions == 0 {
                self.inner.set_status(&session.id, SessionStatus::Idle)?;
            }
        }
        Ok(())
    }

    /// ADR-0004: toggles Plan Mode for one Session. jcode has no live
    /// switch — the flag shapes the **next** turn's argv (`--tool-profile
    /// minimal` plus `--disabled-tools`), so a turn already running is
    /// unaffected.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown Session id.
    #[tracing::instrument(level = "debug", skip(self), err(Display))]
    pub fn set_plan_mode(&self, session_id: &str, active: bool) -> Result<PlanModeResult> {
        let session_id = require_arg("setPlanMode sessionId", session_id)?;
        let session = self.require_session(session_id)?;
        lock(&self.inner.plan_modes).insert(session.id.clone(), active);
        let result = plan_mode::apply_plan_mode(active);
        self.inner.sink.emit(
            "plan.mode",
            json!({
                "sessionId": session.id,
                "sessionRef": session.native_ref,
                "active": active,
                "enforced": result.enforced,
            }),
        );
        Ok(result)
    }

    /// Selects the model for this Session. jcode re-reads `-m` per turn, so
    /// the switch takes effect on the next turn.
    ///
    /// # Errors
    ///
    /// Returns an error for blank arguments or an unknown Session id.
    #[tracing::instrument(level = "debug", skip(self), err(Display))]
    pub fn set_model(&self, session_id: &str, model: &str) -> Result<()> {
        let session_id = require_arg("setModel sessionId", session_id)?;
        let model = require_arg("setModel model", model)?;
        self.inner
            .sessions
            .set_model(session_id, Some(model.to_string()))?;
        self.inner.emit_sessions();
        Ok(())
    }

    /// Sets Fast mode and reasoning effort for this Session's next turn.
    ///
    /// Both values are persisted in one store mutation; a live child keeps its
    /// original environment and observes changes only when the next turn starts.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown Session id, or a failed index write.
    #[tracing::instrument(level = "debug", skip(self), err(Display))]
    pub fn set_run_options(
        &self,
        session_id: &str,
        fast_mode: bool,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<SessionView> {
        let session_id = require_arg("setRunOptions sessionId", session_id)?;
        let session =
            self.inner
                .sessions
                .set_run_options(session_id, fast_mode, reasoning_effort)?;
        self.inner.emit_sessions();
        Ok(SessionView::from(session))
    }

    /// Answers a pending `eht_question`, unblocking the bridge thread.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown request id (already answered,
    /// or rejected by [`EhtApp::shutdown`]).
    pub fn answer_question(&self, request_id: &str, answer: &str) -> Result<()> {
        let request_id = require_arg("answerQuestion requestId", request_id)?;
        let pending = lock(&self.inner.pending).remove(request_id);
        let Some(pending) = pending else {
            bail!("Unknown question: {request_id}");
        };
        // The model resumes work the moment it has the answer; jcode emits no
        // status of its own until the turn ends.
        if let Some(session) = self.inner.sessions.get(&pending.session_id)
            && session.status == SessionStatus::WaitingForInput
            && let Err(error) = self.inner.set_status(&session.id, SessionStatus::Running)
        {
            self.inner.reject_pending_question(&pending);
            return Err(error);
        }
        let _ = pending.answer.send(Ok(answer.to_string()));
        Ok(())
    }

    /// The webview (re)connected. A reload loses everything the UI keeps
    /// client-side, so the sidebar and every open question modal are re-sent.
    pub fn stream_reconnected(&self) {
        self.inner.emit_sessions();
        let plan_modes: Vec<Value> = lock(&self.inner.plan_modes)
            .iter()
            .filter_map(|(session_id, active)| {
                self.inner.sessions.get(session_id).map(|session| {
                    json!({
                        "sessionId": session.id,
                        "sessionRef": session.native_ref,
                        "active": *active,
                        "enforced": *active,
                    })
                })
            })
            .collect();
        for payload in plan_modes {
            self.inner.sink.emit("plan.mode", payload);
        }
        let replay: Vec<Value> = lock(&self.inner.pending)
            .iter()
            .map(|(request_id, p)| {
                question_payload(
                    request_id,
                    &p.session_id,
                    &p.session_ref,
                    &p.question,
                    p.options.as_ref(),
                )
            })
            .collect();
        for payload in replay {
            self.inner.sink.emit("tool.question", payload);
        }
    }

    /// Stops every live turn and rejects every pending question so no bridge
    /// thread stays parked forever.
    pub fn shutdown(&self) {
        let pending: Vec<PendingQuestion> =
            lock(&self.inner.pending).drain().map(|(_, p)| p).collect();
        for p in pending {
            let _ = p.answer.send(Err("app shutting down".to_string()));
        }
        let runs: Vec<ActiveRun> = lock(&self.inner.runs).drain().map(|(_, r)| r).collect();
        for run in runs {
            run.handle.cancel();
        }
    }

    /// Current Visibility Mode per output category (CONTEXT.md).
    #[must_use]
    pub fn visibility(&self) -> VisibilitySettings {
        *lock(&self.inner.visibility)
    }

    /// Overwrites the Visibility Mode of one category. Both arguments are
    /// enum-typed, so the Deno shell's string validation is now the decoder's.
    pub fn set_visibility(&self, category: VisibilityCategory, mode: VisibilityMode) {
        lock(&self.inner.visibility).set_mode(category, mode);
    }

    fn require_session(&self, session_id: &str) -> Result<Session> {
        self.inner
            .sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown session: {session_id}"))
    }
}

impl Inner {
    fn new(sink: Arc<dyn EventSink>) -> Self {
        Self {
            sink,
            socket: OnceLock::new(),
            sessions: SessionStore::new(),
            workspaces: WorkspaceStore::new(),
            pending: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            plan_modes: Mutex::new(HashMap::new()),
            visibility: Mutex::new(VisibilitySettings::default()),
            turn_seq: AtomicU64::new(0),
        }
    }
}

/// EHT's three tools, wired to the shared state (ADR-0012). The bridge serves
/// these to every jcode child for the app's lifetime.
fn build_tools(inner: &Arc<Inner>) -> Vec<EhtTool> {
    let html = Arc::clone(inner);
    let question = Arc::clone(inner);
    let plan = Arc::clone(inner);
    vec![
        tools::html_tool(move |blocks: Vec<GridBlock>| {
            html.sink.emit(
                "tool.html",
                json!({ "sessionRef": html.attribution(), "blocks": blocks }),
            );
        }),
        tools::question_tool(move |q: Question| question.ask_question(q)),
        plan_mode::plan_tool(move |d: PlanDecision| {
            plan.sink.emit(
                "tool.plan",
                json!({
                    "sessionRef": plan.attribution(),
                    "title": d.title,
                    "html": d.html,
                    "options": d.options,
                    "choice": d.choice,
                    "label": d.label,
                }),
            );
        }),
    ]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "test-only seams")]
impl EhtApp {
    /// Test seam: an app whose tool handlers are fully wired but which owns no
    /// [`ToolBridge`], so no jcode child process is ever involved. The
    /// production path in [`EhtApp::new`] is unchanged.
    fn new_for_tests(sink: Arc<dyn EventSink>) -> Self {
        Self {
            inner: Arc::new(Inner::new(sink)),
            _bridge: None,
        }
    }

    #[cfg(unix)]
    fn new_for_tests_with_bridge(sink: Arc<dyn EventSink>) -> Self {
        let inner = Arc::new(Inner::new(sink));
        let bridge = ToolBridge::start(build_tools(&inner)).unwrap();
        let _ = inner.socket.set(bridge.socket_path().to_path_buf());
        Self {
            inner,
            _bridge: Some(bridge),
        }
    }

    /// Test seam: a Session in a known status without going through jcode's
    /// auth check.
    fn seed_session(
        &self,
        workspace_path: &std::path::Path,
        native_ref: &str,
        status: SessionStatus,
    ) -> Session {
        let workspace = Workspace {
            path: workspace_path.to_path_buf(),
        };
        let session = self
            .inner
            .sessions
            .create(AUTO_PROVIDER, &workspace, native_ref)
            .unwrap();
        self.inner.sessions.set_status(&session.id, status).unwrap()
    }

    fn tool(&self, name: &str) -> EhtTool {
        build_tools(&self.inner)
            .into_iter()
            .find(|t| t.name == name)
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    #[cfg(unix)]
    use std::io::{BufRead, BufReader, Write};
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct Recorder {
        events: Mutex<Vec<(String, Value)>>,
    }

    impl EventSink for Recorder {
        fn emit(&self, event: &str, payload: Value) {
            lock(&self.events).push((event.to_string(), payload));
        }
    }

    impl Recorder {
        fn payloads(&self, event: &str) -> Vec<Value> {
            lock(&self.events)
                .iter()
                .filter(|(name, _)| name == event)
                .map(|(_, p)| p.clone())
                .collect()
        }

        fn clear(&self) {
            lock(&self.events).clear();
        }
    }

    struct Harness {
        app: Arc<EhtApp>,
        sink: Arc<Recorder>,
        workspace: tempfile::TempDir,
    }

    fn harness() -> Harness {
        let workspace = tempfile::tempdir().unwrap();
        let sink = Arc::new(Recorder::default());
        let app = EhtApp::new_for_tests(Arc::clone(&sink) as Arc<dyn EventSink>);
        Harness {
            app: Arc::new(app),
            sink,
            workspace,
        }
    }

    /// Blocks until `cond` holds, so the tests never sleep a fixed duration.
    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition never became true");
    }

    fn ask(app: &Arc<EhtApp>) -> std::thread::JoinHandle<Result<Value, String>> {
        let tool = app.tool(tools::EHT_QUESTION_TOOL);
        std::thread::spawn(move || {
            (tool.handler)(json!({ "question": "ship it?", "options": ["yes", "no"] }))
        })
    }

    #[cfg(unix)]
    fn call_tool(socket: &std::path::Path, id: u64, name: &str, arguments: &Value) -> Value {
        let stream = UnixStream::connect(socket).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        writer.write_all(frame.to_string().as_bytes()).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    #[test]
    fn question_attribution_needs_exactly_one_active_session() {
        let h = harness();
        let tool = h.app.tool(tools::EHT_QUESTION_TOOL);

        // Zero active sessions: nothing could ever answer.
        let err = (tool.handler)(json!({ "question": "q" })).unwrap_err();
        assert!(err.contains("no active session"), "{err}");

        h.app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Idle);
        let err = (tool.handler)(json!({ "question": "q" })).unwrap_err();
        assert!(err.contains("no active session"), "{err}");

        // Two active sessions: attribution would be a guess.
        h.app
            .seed_session(h.workspace.path(), "jc-2", SessionStatus::Running);
        h.app
            .seed_session(h.workspace.path(), "jc-3", SessionStatus::WaitingForInput);
        let err = (tool.handler)(json!({ "question": "q" })).unwrap_err();
        assert!(err.contains("2 active sessions"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn send_prompt_attributes_mcp_tools_before_spawn_returns() {
        let _process_lock = jcode::test_process_lock();
        let _binary = jcode::TestEnvGuard::set_binary("true");
        let workspace = tempfile::tempdir().unwrap();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_bridge(
            Arc::clone(&sink) as Arc<dyn EventSink>
        ));
        let session = app.seed_session(workspace.path(), "native-current", SessionStatus::Idle);
        let socket = app.inner.socket.get().cloned().unwrap();

        let hook_app = Arc::clone(&app);
        let hook_sink = Arc::clone(&sink);
        jcode::set_spawn_run_hook(Some(Arc::new(move || {
            let asking = std::thread::spawn({
                let socket = socket.clone();
                move || {
                    call_tool(
                        &socket,
                        1,
                        tools::EHT_QUESTION_TOOL,
                        &json!({ "question": "ship it?", "options": ["yes", "no"] }),
                    )
                }
            });
            wait_until(|| !hook_sink.payloads("tool.question").is_empty());
            let asked = hook_sink.payloads("tool.question").remove(0);
            assert_eq!(asked["sessionRef"], "native-current");
            hook_app
                .answer_question(asked["requestId"].as_str().unwrap(), "yes")
                .unwrap();
            let question_reply = asking.join().unwrap();
            assert_eq!(question_reply["result"]["isError"], false);

            let html_reply = call_tool(
                &socket,
                2,
                tools::EHT_HTML_TOOL,
                &json!({
                    "blocks": [{
                        "row": 0,
                        "col": 0,
                        "colSpan": 1,
                        "rowSpan": 1,
                        "contentType": "html",
                        "content": "<p>early</p>"
                    }]
                }),
            );
            assert_eq!(html_reply["result"]["isError"], false);
            let html = hook_sink.payloads("tool.html").pop().unwrap();
            assert_eq!(html["sessionRef"], "native-current");

            let plan_reply = call_tool(
                &socket,
                3,
                plan_mode::EHT_PLAN_TOOL,
                &json!({
                    "title": "Early plan",
                    "html": "<p>Plan</p>",
                    "options": ["yes", "no", "later", "inspect", "cancel"],
                    "choice": 1
                }),
            );
            assert_eq!(plan_reply["result"]["isError"], false);
            let plan = hook_sink.payloads("tool.plan").pop().unwrap();
            assert_eq!(plan["sessionRef"], "native-current");
        })));

        let result = app.send_prompt(&session.id, "before-return");
        jcode::set_spawn_run_hook(None);
        result.unwrap();
        wait_until(|| {
            app.list_sessions()
                .first()
                .is_some_and(|session| session.status == SessionStatus::Idle)
        });

        app.shutdown();
    }

    #[test]
    fn question_round_trips_through_the_ui_answer() {
        let h = harness();
        h.app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        h.sink.clear();

        let asking = ask(&h.app);
        wait_until(|| !h.sink.payloads("tool.question").is_empty());

        let asked = h.sink.payloads("tool.question").remove(0);
        assert_eq!(asked["sessionRef"], json!("jc-1"));
        assert_eq!(asked["question"], json!("ship it?"));
        assert_eq!(asked["options"], json!(["yes", "no"]));
        assert_eq!(
            h.app.list_sessions()[0].status,
            SessionStatus::WaitingForInput
        );

        let request_id = asked["requestId"].as_str().unwrap().to_string();
        assert!(
            h.app.answer_question("no-such-request", "yes").is_err(),
            "an unknown request id must not be silently accepted"
        );
        h.app.answer_question(&request_id, "yes").unwrap();

        // The tool result envelope belongs to tools.rs; what this slice owes
        // the model is the user's answer reaching the blocked call.
        let result = asking.join().unwrap().unwrap();
        assert!(result.to_string().contains("yes"), "{result}");
        assert_eq!(h.app.list_sessions()[0].status, SessionStatus::Running);
        // The request id is spent.
        assert!(h.app.answer_question(&request_id, "yes").is_err());
    }

    #[test]
    fn interrupt_rejects_a_pending_question_and_removes_the_modal() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        let asking = ask(&h.app);
        wait_until(|| !lock(&h.app.inner.pending).is_empty());
        let asked = h.sink.payloads("tool.question").remove(0);
        let request_id = asked["requestId"].as_str().unwrap().to_string();

        h.app.interrupt(&session.id).unwrap();

        let err = asking.join().unwrap().unwrap_err();
        assert_eq!(err, "eht_question: cancelled");
        assert!(lock(&h.app.inner.pending).is_empty());
        assert_eq!(h.app.list_sessions()[0].status, SessionStatus::Idle);
        assert_eq!(
            h.sink.payloads("tool.question.cancelled"),
            vec![json!({
                "requestId": request_id,
                "sessionId": session.id,
                "sessionRef": "jc-1"
            })]
        );
    }

    #[test]
    fn shutdown_unblocks_a_pending_question() {
        let h = harness();
        h.app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        let asking = ask(&h.app);
        wait_until(|| !lock(&h.app.inner.pending).is_empty());

        h.app.shutdown();

        let err = asking.join().unwrap().unwrap_err();
        assert!(
            err.contains("shutting down") || err.contains("stopped before"),
            "{err}"
        );
        assert!(lock(&h.app.inner.pending).is_empty());
    }

    #[test]
    fn stream_reconnected_replays_the_sidebar_and_open_questions() {
        let h = harness();
        h.app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        let session = h.app.list_sessions().remove(0);
        h.app.set_plan_mode(&session.id, true).unwrap();
        let asking = ask(&h.app);
        wait_until(|| !lock(&h.app.inner.pending).is_empty());
        h.sink.clear();

        h.app.stream_reconnected();

        assert_eq!(h.sink.payloads("sessions").len(), 1);
        let replayed = h.sink.payloads("tool.question");
        assert_eq!(replayed.len(), 1, "a reload must not strand the modal");
        assert_eq!(replayed[0]["question"], json!("ship it?"));
        assert_eq!(replayed[0]["sessionRef"], json!("jc-1"));
        assert_eq!(
            h.sink.payloads("plan.mode"),
            vec![json!({
                "sessionId": session.id.clone(),
                "sessionRef": "jc-1",
                "active": true,
                "enforced": true
            })]
        );

        h.app.shutdown();
        let _ = asking.join();
    }

    #[test]
    fn set_plan_mode_echoes_the_toggle_to_the_ui() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Idle);
        h.sink.clear();

        let result = h.app.set_plan_mode(&session.id, true).unwrap();

        assert!(
            result.enforced,
            "jcode supports per-tool disable (ADR-0004)"
        );
        assert_eq!(
            h.sink.payloads("plan.mode"),
            vec![json!({
                "sessionId": session.id.clone(),
                "sessionRef": "jc-1",
                "active": true,
                "enforced": true
            })]
        );
        assert_eq!(lock(&h.app.inner.plan_modes).get(&session.id), Some(&true));

        assert!(h.app.set_plan_mode("nope", true).is_err());
        assert!(h.app.set_plan_mode("  ", true).is_err());
    }

    #[test]
    fn visibility_settings_survive_a_change() {
        let h = harness();
        assert_eq!(h.app.visibility().thought, VisibilityMode::Hidden);

        h.app
            .set_visibility(VisibilityCategory::Thought, VisibilityMode::Full);

        assert_eq!(h.app.visibility().thought, VisibilityMode::Full);
        assert_eq!(
            h.app.visibility().user_output,
            VisibilityMode::Rolling,
            "one category must not disturb the others"
        );
    }

    #[test]
    fn session_view_includes_the_persisted_model() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Idle);

        h.app.set_model(&session.id, "gpt-5").unwrap();

        let view = h.app.list_sessions().remove(0);
        assert_eq!(view.model.as_deref(), Some("gpt-5"));
        assert_eq!(serde_json::to_value(view).unwrap()["model"], "gpt-5");
    }
}
