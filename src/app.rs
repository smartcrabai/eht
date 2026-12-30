//! EHT orchestrator — the single object the terminal UI drives.
//!
//! The jcode Rust SDK drives persistent sessions over the user's shared
//! harness runtime. Each turn uses a worker thread because the SDK is blocking;
//! SDK session events are projected onto EHT's stable push events.
//!
//! - ADR-0001: EHT stores native SDK session references in its workspace index.
//! - ADR-0002: EHT remembers the chosen Provider; the SDK currently cannot bind
//!   a session to a specific Provider, so only the runtime's actual route runs.
//! - ADR-0004: Plan Mode configures an allowlist on the next turn.
//! - ADR-0015: EHT tools are per-session custom SDK tools, not home MCP servers.

mod advisor;
mod fallback;
pub(crate) mod held;
mod history;
mod monitor;
mod permission;
mod skill_call;
mod steering;
mod woken;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow, bail};
use jcode_sdk::api::{ApiEvent, ErrorCode};
use jcode_sdk::{
    CreateSessionOptions, ErrorKind, EventStream, JcodeClient, SessionToolDefinition,
    ToolConfiguration,
};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use jcode_fallback::CooldownTable;

use self::fallback::{ChildModels, Fallback, Recovery};
pub use self::skill_call::SkillList;
use self::woken::{Attached, Feed};
use crate::browser::{BrowserServer, Page};
use crate::config;
use crate::config::{Config, DefaultMode};
use crate::event::{StreamChunk, ToolBlock, TurnAccumulator};
use crate::input_queue::{InputQueue, Origin};
use crate::jcode;
use crate::mcp;
use crate::models::{self, Choice, ModelSpec};
use crate::plan_mode::{self, PlanModeResult, PlanProposal};
use crate::session::{SessionStore, WorkspaceStore};
use crate::skill_state::{RunPhase, RunState, SkillStore, StepStatus, coding_spec, step_prompt};
use crate::skills::Skill;
use crate::tools::{self, EhtTool, Question};
use crate::types::{
    AUTO_PROVIDER, CapabilityFlags, GridBlock, JCODE_CAPABILITIES, ProviderId, ReasoningEffort,
    Session, SessionStatus, VisibilityCategory, VisibilityMode, VisibilitySettings, Workspace,
};

type JcodeConnector = Arc<dyn Fn() -> Result<JcodeClient> + Send + Sync>;

const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long quitting waits for the daemon to be asked to stop the turns.
const QUIT_CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
const QUESTION_CONTINUATION_TIMEOUT: Duration = Duration::from_secs(110);

/// How long a custom tool waits for jcode's events about its call, which the
/// request to run it can overtake. They are already on their way, so the limit
/// is met only when jcode sends none.
const CARD_WAIT: Duration = Duration::from_secs(1);

/// Name of the workflow tool.
const EHT_WORKFLOW_TOOL: &str = "eht_workflow";

/// How long `/mcp` waits for jcode to settle its MCP servers.
const MCP_READY_WAIT: Duration = Duration::from_secs(3);
/// How long an attached connection is kept for the next request, and how long
/// jcode may take to free the runtime of one that closed.
const ATTACH_LINGER: Duration = Duration::from_secs(2);

/// Tells the model that the call of `tool` returned without an answer.
fn no_answer_yet(tool: &str) -> String {
    format!(
        "The user has not answered yet. Call {tool} again with exactly the same arguments to keep waiting; do not ask again or proceed without the answer."
    )
}

/// `eht.session.created`, created once against the global meter provider.
static SESSIONS_CREATED: LazyLock<Counter<u64>> = LazyLock::new(|| {
    opentelemetry::global::meter("eht")
        .u64_counter("eht.session.created")
        .with_description("Sessions created")
        .build()
});

static TURNS: LazyLock<Counter<u64>> = LazyLock::new(|| {
    opentelemetry::global::meter("eht")
        .u64_counter("eht.turn.count")
        .with_description("Completed EHT turns")
        .build()
});
static TURN_DURATION: LazyLock<Histogram<f64>> = LazyLock::new(|| {
    opentelemetry::global::meter("eht")
        .f64_histogram("eht.turn.duration")
        .with_unit("s")
        .with_description("EHT turn duration")
        .build()
});
static TOOL_CALLS: LazyLock<Counter<u64>> = LazyLock::new(|| {
    opentelemetry::global::meter("eht")
        .u64_counter("eht.tool.calls")
        .with_description("EHT custom tool calls")
        .build()
});
static TOOL_DURATION: LazyLock<Histogram<f64>> = LazyLock::new(|| {
    opentelemetry::global::meter("eht")
        .f64_histogram("eht.tool.duration")
        .with_unit("s")
        .with_description("EHT custom tool duration")
        .build()
});

fn record_turn_metrics(started_at: Instant) {
    TURNS.add(1, &[]);
    TURN_DURATION.record(started_at.elapsed().as_secs_f64(), &[]);
}

/// Push channel to the UI; unit tests record the pairs.
pub trait EventSink: Send + Sync {
    /// Deliver one UI event. Names and payload shapes are the contract
    /// `tui::model` folds.
    fn emit(&self, event: &str, payload: Value);
}

/// One row of the Provider picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderView {
    pub id: ProviderId,
    pub display_name: String,
    /// jcode auth status, including the SDK's provider-binding limitation.
    pub status: String,
    pub available: bool,
    pub capabilities: CapabilityFlags,
    /// Copyable `eht login` line for this Provider; for `auto`, set only when
    /// no Provider is logged in.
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
    /// The mode of the next turn; `None` when the config cannot be read.
    #[serde(default)]
    pub mode: Option<String>,
    /// The effort of the model spec in use, which applies without
    /// `reasoning_effort`.
    #[serde(default)]
    pub model_effort: Option<ReasoningEffort>,
    /// `models.reasoning_effort`, which applies without either.
    #[serde(default)]
    pub config_effort: Option<ReasoningEffort>,
}

impl SessionView {
    /// Whether a turn is under way, which includes waiting for an answer.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(
            self.status,
            SessionStatus::Running | SessionStatus::WaitingForInput
        )
    }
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
            mode: None,
            model_effort: s.model_effort,
            config_effort: None,
        }
    }
}

/// One `eht_question` or permission request awaiting the user's answer
/// through the UI.
#[derive(Clone)]
struct PendingQuestion {
    request_id: String,
    session_id: String,
    session_ref: String,
    /// Base64 PNG shown above the question in the browser (spec review).
    image_png: Option<String>,
    question: String,
    options: Option<Vec<String>>,
    answer: Arc<QuestionAnswer>,
    /// Set for a permission request of the daemon.
    permission: Option<permission::Permission>,
    /// Set for a question that a tool asks on its own before it goes on.
    approval: Option<Approval>,
}

/// Lets a repeated tool call go on with the question it already asked.
#[derive(Clone)]
struct Approval {
    /// The tool and its arguments.
    call: String,
    /// What the tool found out before it asked.
    log: String,
    /// Asked like a permission: in the dock only, and no typed answer.
    consent: bool,
}

#[derive(Default)]
struct QuestionAnswer {
    value: Mutex<Option<Result<String, String>>>,
    ready: Condvar,
}

impl QuestionAnswer {
    fn complete(&self, value: Result<String, String>) -> bool {
        let mut slot = lock(&self.value);
        if slot.is_some() {
            return false;
        }
        *slot = Some(value);
        self.ready.notify_all();
        true
    }

    fn wait_timeout(&self, timeout: Duration) -> Option<Result<String, String>> {
        let slot = lock(&self.value);
        let (mut slot, _) = self
            .ready
            .wait_timeout_while(slot, timeout, |value| value.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.take()
    }

    fn is_answered(&self) -> bool {
        lock(&self.value).is_some()
    }
}

#[derive(Clone, Copy)]
enum PumpMode {
    RetireRun,
    AdoptedDaemon { stopped: bool },
}
impl PumpMode {
    const fn can_publish(self) -> bool {
        !matches!(self, Self::AdoptedDaemon { stopped: true })
    }

    const fn following(self) -> Self {
        match self {
            Self::RetireRun => self,
            Self::AdoptedDaemon { .. } => Self::AdoptedDaemon { stopped: false },
        }
    }
}

/// Cancellation state for one SDK-driven turn.
#[derive(Default)]
struct RunControl {
    state: Mutex<RunControlState>,
    completed: Condvar,
    /// Whether inputs may join the turn now.
    steering: Mutex<bool>,
    /// The hidden instructions that go with the prompt: a skill's body.
    reminder: Mutex<Option<String>>,
    /// A repetition of `/loop`, or a step of the skill run one led to.
    of_loop: bool,
    /// The monitor whose notification the prompt is.
    monitor: Option<String>,
    /// The selected view at the start of this turn, never a later selection.
    output_generation: Option<u64>,
    /// An adopted daemon turn can finish before the input that owns this run.
    output_part: AtomicU64,
    /// A turn that may not write: Plan Mode or `PlanGoal` planning.
    planning: AtomicBool,
    /// Set for a turn that jcode started.
    woken_at: OnceLock<SystemTime>,
    /// The lock a turn that jcode started holds on from the idle connection.
    waiting: OnceLock<Arc<File>>,
}

#[derive(Default, PartialEq, Eq)]
enum MessageState {
    #[default]
    NotSent,
    Sending,
    Sent,
}

#[derive(Default)]
enum CancellationState {
    #[default]
    NotRequested,
    Requested {
        deadline: Instant,
    },
    Sent {
        deadline: Instant,
    },
}

#[derive(Default)]
struct RunControlState {
    cancellation: CancellationState,
    message: MessageState,
    completed: bool,
    client: Option<JcodeClient>,
    native_ref: Option<String>,
    /// Set once the cancel request is through, whatever the daemon replied.
    cancel_returned: Arc<AtomicBool>,
}

impl RunControl {
    fn install(&self, client: JcodeClient, native_ref: String) {
        let request = {
            let mut state = lock(&self.state);
            state.client = Some(client);
            state.native_ref = Some(native_ref);
            Self::take_cancel_request(&mut state)
        };
        Self::request_cancel(request);
    }

    fn connection(&self) -> Option<(JcodeClient, String)> {
        let state = lock(&self.state);
        Some((state.client.clone()?, state.native_ref.clone()?))
    }

    /// Whether quitting now would leave the daemon without a cancel request it
    /// still needs. A prompt that was never sent needs none.
    fn owes_cancel(&self) -> bool {
        let state = lock(&self.state);
        !state.completed
            && match state.message {
                MessageState::NotSent => false,
                MessageState::Sending => true,
                MessageState::Sent => !state.cancel_returned.load(Ordering::Acquire),
            }
    }

    /// Ask the model to go on with a turn whose prompt the transcript has.
    fn send_continuation(&self) -> Result<bool> {
        lock(&self.state).message = MessageState::NotSent;
        self.send(|client, native_ref| {
            client.send_system_reminder(native_ref, jcode_sdk::turn_retry::CONTINUATION_REMINDER)
        })
    }

    fn send_message(&self, prompt: &str) -> Result<bool> {
        let reminder = lock(&self.reminder).clone();
        self.send(|client, native_ref| {
            client.send_message_with_reminder(
                native_ref,
                prompt,
                Vec::new(),
                reminder.as_deref(),
                None,
            )
        })
    }

    /// Put one message on the wire unless the turn was interrupted.
    fn send(
        &self,
        write: impl FnOnce(&JcodeClient, &str) -> jcode_sdk::Result<()>,
    ) -> Result<bool> {
        let (client, native_ref) = {
            let mut state = lock(&self.state);
            if !matches!(&state.cancellation, CancellationState::NotRequested) {
                return Ok(false);
            }
            if state.message != MessageState::NotSent {
                bail!("SDK session already received a message for this turn");
            }
            let (Some(client), Some(native_ref)) = (state.client.clone(), state.native_ref.clone())
            else {
                bail!("SDK session was not attached before sending the prompt");
            };
            state.message = MessageState::Sending;
            (client, native_ref)
        };
        let result = write(&client, &native_ref);
        let request = {
            let mut state = lock(&self.state);
            state.message = if result.is_ok() {
                MessageState::Sent
            } else {
                MessageState::NotSent
            };
            Self::take_cancel_request(&mut state)
        };
        Self::request_cancel(request);
        result?;
        Ok(true)
    }

    /// Send the next SKILL.state step after a `TurnDone`: the SDK turn is
    /// over, so the one-message-per-turn guard is lifted before resending.
    fn send_step(&self, prompt: &str) -> Result<bool> {
        lock(&self.state).message = MessageState::NotSent;
        self.send_message(prompt)
    }

    /// Decide on the cancellation without asking the daemon yet.
    fn mark_cancelled(&self) {
        let mut state = lock(&self.state);
        if !state.completed && matches!(&state.cancellation, CancellationState::NotRequested) {
            state.cancellation = CancellationState::Requested {
                deadline: Instant::now() + CANCEL_SETTLE_TIMEOUT,
            };
        }
    }

    fn cancel(&self) {
        self.mark_cancelled();
        let request = {
            let mut state = lock(&self.state);
            if state.completed {
                return;
            }
            Self::take_cancel_request(&mut state)
        };
        Self::request_cancel(request);
    }

    fn is_cancelled(&self) -> bool {
        !matches!(
            &lock(&self.state).cancellation,
            CancellationState::NotRequested
        )
    }

    fn cancellation_expired(&self) -> bool {
        match &lock(&self.state).cancellation {
            CancellationState::NotRequested => false,
            CancellationState::Requested { deadline } | CancellationState::Sent { deadline } => {
                Instant::now() >= *deadline
            }
        }
    }

    fn wait_for_completion(&self, timeout: Duration) -> bool {
        let state = lock(&self.state);
        let (state, _) = self
            .completed
            .wait_timeout_while(state, timeout, |state| !state.completed)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.completed
    }

    fn complete(&self) {
        lock(&self.state).completed = true;
        self.completed.notify_all();
    }

    /// Take on a turn that the daemon started: it can be cancelled as one that
    /// EHT sent a message for.
    fn adopt(&self) {
        let request = {
            let mut state = lock(&self.state);
            state.message = MessageState::Sent;
            Self::take_cancel_request(&mut state)
        };
        Self::request_cancel(request);
    }

    /// The adopted turn is over; this turn's own message may follow.
    fn release(&self) {
        lock(&self.state).message = MessageState::NotSent;
    }

    fn take_cancel_request(state: &mut RunControlState) -> Option<CancelRequest> {
        if state.message != MessageState::Sent {
            return None;
        }
        let deadline = match &state.cancellation {
            CancellationState::Requested { deadline } => *deadline,
            CancellationState::NotRequested | CancellationState::Sent { .. } => return None,
        };
        let request = Some(Self::cancel_request(state)?);
        state.cancellation = CancellationState::Sent { deadline };
        request
    }

    /// Whether the pump goes on because the daemon started another turn with a
    /// late input. After an interrupt that turn must stop as well.
    fn follows(&self, running_again: bool) -> bool {
        if running_again && self.is_cancelled() {
            let request = Self::cancel_request(&lock(&self.state));
            Self::request_cancel(request);
        }
        running_again
    }

    fn cancel_request(state: &RunControlState) -> Option<CancelRequest> {
        Some(CancelRequest {
            client: state.client.clone()?,
            native_ref: state.native_ref.clone()?,
            returned: Arc::clone(&state.cancel_returned),
        })
    }

    fn request_cancel(request: Option<CancelRequest>) {
        let Some(CancelRequest {
            client,
            native_ref,
            returned,
        }) = request
        else {
            return;
        };
        if let Err(error) = std::thread::Builder::new()
            .name("eht-jcode-cancel".to_string())
            .spawn(move || {
                if let Err(error) = client.cancel(&native_ref) {
                    tracing::warn!(%error, session_ref = %native_ref, "jcode SDK cancellation failed");
                }
                returned.store(true, Ordering::Release);
            })
        {
            tracing::warn!(%error, "could not start jcode SDK cancellation request");
        }
    }
}

struct CancelRequest {
    client: JcodeClient,
    native_ref: String,
    returned: Arc<AtomicBool>,
}

/// One active turn, keyed by its EHT Session id.
struct ActiveRun {
    turn: u64,
    control: Arc<RunControl>,
    started_at: Instant,
    /// Read when the turn started; the whole turn goes by it.
    config: Arc<Config>,
}

/// State shared between the public API and the SDK event worker.
struct Inner {
    sink: Arc<dyn EventSink>,
    connect: JcodeConnector,
    /// By Session id, the connection that keeps a native session alive while it
    /// has no prompt; jcode drops such a session 30 s after its last client.
    unsent: Mutex<HashMap<String, JcodeClient>>,
    /// By Session id, a connection that attached a moment ago, kept for
    /// [`ATTACH_LINGER`]: jcode frees the runtime of a Session whose turn
    /// failed only some time after its last connection closed, and until then
    /// refuses, or never answers, an attach that follows.
    recent: Arc<Mutex<HashMap<String, (JcodeClient, Instant)>>>,
    /// User config directory; `None` in tests and without a home directory.
    config_dir: Option<PathBuf>,
    /// Root of everything EHT writes; never inside a workspace.
    state_root: PathBuf,
    /// Lazily started terminal-browser page server; `None` when it cannot bind.
    browser_once: std::sync::OnceLock<Option<Arc<BrowserServer>>>,
    /// Workflow names the user approved with "don't ask again" (per process).
    workflow_approved: Mutex<HashSet<String>>,
    workflows: crate::workflow::WorkflowRegistry,
    subagent_slots: crate::subagent::SubagentSlots,
    /// What `/loop` counts outside its Session's own turns.
    loop_ledger: Arc<crate::loop_run::Ledger>,
    /// The id of the input that `/loop` or a monitor is about to send.
    expected: Mutex<Option<(String, Origin)>>,
    monitors: Arc<crate::monitor::Monitors>,
    /// Active SKILL.state runs by Session id.
    skill_runs: Mutex<HashMap<String, Arc<RunState>>>,
    /// Session mode (`Interactive` / `PlanGoal`); absent means the config default.
    modes: Mutex<HashMap<String, DefaultMode>>,
    /// The runtime's Provider of each Session, as far as it is known.
    runtime_providers: Mutex<HashMap<String, String>>,
    /// Makes one mode or effort step at a time.
    switching: Mutex<()>,
    /// Plans the user approved, consumed when the approving turn ends.
    plan_approvals: Mutex<HashMap<String, PlanApproval>>,
    sessions: SessionStore,
    workspaces: WorkspaceStore,
    pending: Mutex<HashMap<String, PendingQuestion>>,
    /// How long one tool call waits for an answer; tests shorten it.
    question_wait: Mutex<Duration>,
    runs: Mutex<HashMap<String, ActiveRun>>,
    /// By Session id, the connection that stays attached between two turns.
    /// Where jcode keeps the status files of its background tasks.
    task_dir: Mutex<PathBuf>,
    attached: Mutex<HashMap<String, Attached>>,
    /// The Session on screen, the only one EHT stays attached to.
    current: Mutex<Option<String>>,
    /// Sessions in which a `/loop` turn ran; EHT does not stay attached to them.
    looped: Mutex<HashSet<String>>,
    /// jcode's skills by Session id, as last listed. Only shown: a call reads
    /// the list again.
    skills: Mutex<HashMap<String, Vec<Skill>>>,
    /// `~/.claude/skills`; `None` in tests and without a home directory.
    claude_skills: Option<PathBuf>,
    /// Where jcode keeps its sessions, to check an imported one against.
    jcode_home: Option<PathBuf>,
    import_line: Mutex<Option<String>>,
    /// Accepted inputs by Session id that the model has not received yet.
    /// Never locked while waiting for `runs`.
    inputs: Mutex<HashMap<String, InputQueue>>,
    /// Sessions whose transcript is being restored; their inputs wait.
    restoring: Mutex<HashSet<String>>,
    plan_modes: Mutex<HashMap<String, bool>>,
    /// Models that failed lately; a turn starts past them.
    cooldowns: CooldownTable,
    /// The advisor failure each Session was last told about.
    advisor_failures: advisor::Failures,
    visibility: Mutex<VisibilitySettings>,
    output_selection: Mutex<(u64, Option<String>)>,
    turn_seq: AtomicU64,
    /// Set by `shutdown`, under the `runs` lock: no turn starts after it.
    closing: AtomicBool,
}

/// Where the prompt of a new turn comes from.
#[derive(Clone, Copy)]
enum TurnPrompt<'a> {
    Text(&'a str),
    /// Everything that waits in the Session's input queue.
    Inputs,
}

/// Separates EHT's instructions to the model from what the user typed.
const USER_INPUT_MARKER: &str = "\n\nThe user's input: ";
const PLANGOAL_PREAMBLE: &str = "You are in the goal-setting phase of a PlanGoal session.";
const ULTRACODE_PREAMBLE: &str = "The user invoked ultracode.";

/// Whether EHT put its own instructions before the user's input.
fn is_eht_preamble(text: &str) -> bool {
    text.starts_with(PLANGOAL_PREAMBLE) || text.starts_with(ULTRACODE_PREAMBLE)
}

/// Dynamic Workflows (PR12): the `ultracode` Magic Word asks the model to
/// orchestrate the task as a workflow through `eht_workflow`.
fn expand_ultracode(text: &str) -> String {
    if !crate::domain::magic_words::find_magic_words(text)
        .iter()
        .any(|hit| hit.word == "ultracode")
    {
        return text.to_string();
    }
    format!(
        "{ULTRACODE_PREAMBLE} Orchestrate this task as a dynamic workflow:                  write JavaScript starting with `export const meta` and run it with the                  eht_workflow tool. Inside the script use agent(prompt, options) for                  self-contained subtasks, pipeline/parallel for concurrency, and phase()                  to structure progress. The script must be deterministic (no Date.now,                  Math.random, bare new Date(), or import()). Saved workflows live in                  ~/.config/eht/workflows/ (a project's .eht/workflows/ is also loaded); the built-in deep-research                  workflow is available as `deep-research`.{USER_INPUT_MARKER}{text}"
    )
}

/// Locks a mutex, adopting the guarded value when a previous holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Rejects empty or blank arguments.
fn require_arg<'a>(name: &str, value: &'a str) -> Result<&'a str> {
    if value.trim().is_empty() {
        bail!("{name}: argument must be a non-empty string");
    }
    Ok(value)
}

/// The failed servers of the next `mcp_ready` of `native_ref`; `None` when it
/// does not arrive in time, as while a server is still connecting.
fn await_mcp_ready(events: &EventStream, native_ref: &str) -> Option<BTreeSet<String>> {
    let deadline = Instant::now() + MCP_READY_WAIT;
    loop {
        let wait = deadline.checked_duration_since(Instant::now())?;
        match events.next_timeout(wait)? {
            ApiEvent::McpReady {
                session_id,
                failed_servers,
                ..
            } if session_id == native_ref => return Some(failed_servers.into_iter().collect()),
            _ => {}
        }
    }
}

fn require_session_tools(client: &JcodeClient) -> Result<()> {
    if !client.supports("session_tools") {
        bail!(
            "the connected jcode API bridge `{}` does not advertise `session_tools`; the SDK handshake identifies the API bridge, not the underlying daemon build. Run `jcode server reload` to restart the shared daemon from the installed binary, then relaunch EHT",
            client.server
        );
    }
    Ok(())
}

/// A plan the user approved; consumed once to seed the SKILL.state run.
pub struct PlanApproval {
    title: String,
    html: String,
    label: String,
}

impl Inner {
    fn require_session(&self, session_id: &str) -> Result<Session> {
        self.sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("Unknown session: {session_id}"))
    }

    /// Activate a SKILL.state run on a Session with the built-in coding spec
    /// and drive the first step. `goal` becomes both the initial state goal
    /// and the first observation. Activation fails when a run exists already.
    pub(crate) fn start_skill_run(
        self: &Arc<Self>,
        session_id: &str,
        goal: &str,
        of_loop: bool,
    ) -> Result<()> {
        let session = self.require_session(session_id)?;
        // Jev routing (PR10): one classification picks the run's model before
        // its first prompt. No key, no candidates, or any failure leaves the
        // session default — routing never blocks the run. The config itself
        // must load before any run file is written.
        let config = self.load_config(&session.workspace.path)?;
        let routing = self.begin_work(session_id, &uuid::Uuid::new_v4().to_string());
        let routed = Self::route_models(&config, goal, &|tokens| routing.add(tokens));
        drop(routing);
        if let Some((spec, reason)) = routed {
            match (self.connect)() {
                Ok(client) => {
                    if let Err(error) = client.set_model(&session.native_ref, &spec.model) {
                        tracing::warn!("routing: could not set the routed model: {error}");
                    } else {
                        // A Session with a model of its own sets that again
                        // when the turn starts, so its effort stays.
                        if session.model.is_none() && session.runtime_model.is_none() {
                            self.sessions.set_model_effort(&session.id, spec.effort)?;
                        }
                        self.sink.emit(
                            "routing",
                            json!({
                                "sessionRef": self.session_ref(&session.id),
                                "model": spec.model,
                                "reason": reason,
                            }),
                        );
                    }
                }
                Err(error) => tracing::warn!("routing: could not connect: {error}"),
            }
        }
        let spec = coding_spec();
        let initial = json!({ "goal": goal });
        let state_dir = self.state_dir(&session.workspace.path);
        let store = SkillStore::activate(&state_dir, &session.id, &spec, &initial)
            .map_err(|message| anyhow!(message))?;
        let run = Arc::new(RunState {
            of_loop,
            ..RunState::new(store)
        });
        lock(&self.skill_runs).insert(session.id.clone(), Arc::clone(&run));
        self.emit_skill_state(&session.id, &run);
        let prompt = step_prompt(run.store.spec(), &initial, goal);
        if let Err(error) = self.send_prompt_inner(&session.id, &prompt) {
            lock(&self.skill_runs).remove(&session.id);
            return Err(error);
        }
        Ok(())
    }

    /// Resume a run whose files survive an app restart: the spec hash is
    /// verified before anything is trusted. The SDK history is gone by then,
    /// which the protocol already assumes — every step starts cleared.
    ///
    /// # Errors
    ///
    /// Returns an error when the Session is unknown, already running, has no
    /// valid skill files, or the first step cannot be sent.
    pub(crate) fn resume_skill_run(self: &Arc<Self>, session_id: &str) -> Result<()> {
        let session = self.require_session(session_id)?;
        if lock(&self.skill_runs).contains_key(&session.id) {
            bail!("Session {} already has an active skill run", session.id);
        }
        // Before the run is shown as active.
        self.load_config(&session.workspace.path)?;
        let store = SkillStore::open(&self.state_dir(&session.workspace.path), &session.id)
            .map_err(|message| anyhow!(message))?
            .ok_or_else(|| anyhow!("Session {} has no skill run to resume", session.id))?;
        let state = store.state().map_err(|message| anyhow!(message))?;
        let run = Arc::new(RunState::new(store));
        lock(&self.skill_runs).insert(session.id.clone(), Arc::clone(&run));
        self.emit_skill_state(&session.id, &run);
        let prompt = step_prompt(
            run.store.spec(),
            &state,
            "The run resumes after a restart; continue from the state.",
        );
        if let Err(error) = self.send_prompt_inner(&session.id, &prompt) {
            lock(&self.skill_runs).remove(&session.id);
            return Err(error);
        }
        Ok(())
    }

    fn remember_provider(&self, session_id: &str, provider: Option<&str>) {
        let mut providers = lock(&self.runtime_providers);
        match provider {
            Some(provider) => providers.insert(session_id.to_string(), provider.to_string()),
            None => providers.remove(session_id),
        };
    }

    /// Ask the runtime, for a Session with no turn since EHT started.
    fn learn_provider(&self, session_id: &str) {
        let runtime = self
            .attach_native(session_id)
            .and_then(|(client, session)| Ok(client.get_runtime_info(&session.native_ref)?));
        if let Ok(runtime) = runtime {
            self.remember_provider(session_id, runtime.provider.as_deref());
        }
    }

    /// Whether an override of this Session's native session can be cleared.
    fn clears_effort(&self, session: &Session) -> bool {
        let providers = lock(&self.runtime_providers);
        // Without a runtime answer, a Provider chosen by name is the one a
        // turn is held to; `auto` names none.
        let provider = providers.get(&session.id).unwrap_or(&session.provider);
        clears_with_blank(provider)
    }

    /// The effective mode of one Session: explicit override, else the
    /// configured default.
    fn mode_of(&self, session_id: &str) -> Result<DefaultMode> {
        if let Some(mode) = lock(&self.modes).get(session_id).copied() {
            return Ok(mode);
        }
        let Some(session) = self.sessions.get(session_id) else {
            return Ok(DefaultMode::default());
        };
        let config = self.config_for(session_id, &session.workspace.path)?;
        Ok(config.modes.default.unwrap_or_default())
    }

    /// The user's config under the folder's own one. Fails for a folder that is
    /// not approved (ADR-0029), so this is also the check before a turn or a
    /// session starts.
    fn load_config(&self, workspace: &std::path::Path) -> Result<Config> {
        crate::trust::require_config(&self.state_root, self.config_dir.as_deref(), workspace)
    }

    /// The check on paths that need no config.
    fn require_trust(&self, workspace: &std::path::Path) -> Result<()> {
        crate::trust::require(&self.state_root, self.config_dir.as_deref(), workspace)
    }

    /// The running turn's config, else the files as they are now. Never a
    /// default for a file that cannot be read.
    fn config_for(&self, session_id: &str, workspace: &std::path::Path) -> Result<Arc<Config>> {
        let running = lock(&self.runs)
            .get(session_id)
            .map(|run| Arc::clone(&run.config));
        match running {
            Some(config) => Ok(config),
            None => self.load_config(workspace).map(Arc::new),
        }
    }

    pub(crate) fn send_prompt_inner(self: &Arc<Self>, session_id: &str, text: &str) -> Result<()> {
        let text = require_arg("sendPrompt text", text)?;
        self.start_turn(session_id, TurnPrompt::Text(text))
    }

    fn ensure_no_skill_run(&self, session_id: &str) -> Result<()> {
        if lock(&self.skill_runs)
            .get(session_id)
            .is_some_and(|run| *lock(&run.phase) == RunPhase::Active)
        {
            bail!(
                "Session {session_id} is running a SKILL.state loop; wait for done/blocked or interrupt it"
            );
        }
        Ok(())
    }

    fn restore_session(&self, session: &Session) -> Result<()> {
        if session.native_ref.is_empty() {
            return Ok(());
        }
        let (client, session) = self.attach_native(&session.id)?;
        let messages = match client.get_history(&session.native_ref) {
            Ok(messages) => messages,
            // The Session works without its past.
            Err(error) => {
                self.emit_stream_error(
                    &session.native_ref,
                    format!("could not restore the transcript: {error}"),
                );
                return Ok(());
            }
        };
        if messages.iter().any(|message| message.role == "user") {
            self.prompt_sent(&session.id);
        }
        let events = history::events(
            &session.native_ref,
            &messages,
            crate::tui::model::MAX_TRANSCRIPT_BYTES,
        );
        // It would replace what a running turn has shown in the meantime.
        let runs = lock(&self.runs);
        if !runs.contains_key(&session.id) {
            self.sink.emit(
                "history",
                json!({"sessionRef": session.native_ref, "events": events}),
            );
        }
        Ok(())
    }

    /// A connection attached to the Session's native session, and the Session
    /// with the native ref it then has. A native session that never got a
    /// prompt and is gone, after a daemon restart or an earlier run of EHT, is
    /// created anew: there is nothing in it to lose.
    fn attach_native(&self, session_id: &str) -> Result<(JcodeClient, Session)> {
        let mut unsent = lock(&self.unsent);
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("Unknown session: {session_id}"))?;
        self.require_trust(&session.workspace.path)?;
        if let Some(client) = unsent.get(session_id) {
            // Fails when the daemon or the bridge went away meanwhile.
            if client.ping().is_ok() {
                return Ok((client.clone(), session));
            }
            unsent.remove(session_id);
        }
        let recent = lock(&self.recent).get(session_id).map(|(c, _)| c.clone());
        if let Some(client) = recent.filter(|client| client.ping().is_ok()) {
            return Ok((client, session));
        }
        let mut client = None;
        let attached = after_release(|| {
            let next = (self.connect)()?;
            next.attach_session(&session.native_ref)?;
            client = Some(next);
            Ok(())
        });
        let Err(error) = attached else {
            let client = client.ok_or_else(|| anyhow!("attached without a connection"))?;
            if session.unsent == Some(false) {
                self.keep_recent(session_id, client.clone());
            } else {
                unsent.insert(session.id.clone(), client.clone());
            }
            return Ok((client, session));
        };
        let Some(error) = error.downcast_ref::<jcode_sdk::Error>() else {
            return Err(error);
        };
        if session.unsent == Some(false)
            || error.kind != ErrorKind::Harness(ErrorCode::UnknownSession)
        {
            return Err(error.clone().into());
        }
        let client = (self.connect)()?;
        // A stored transcript that fails to load is not an empty session.
        if client
            .list_sessions()?
            .iter()
            .any(|stored| stored.session_id == session.native_ref)
        {
            return Err(error.clone().into());
        }
        let native =
            client.create_session(Some(session.workspace.path.to_string_lossy().into_owned()))?;
        self.sessions
            .set_native_ref(session_id, &native.session_id)?;
        let session = self.sessions.set_unsent(session_id, true)?;
        unsent.insert(session.id.clone(), client.clone());
        drop(unsent);
        tracing::info!(session_id, native_ref = %session.native_ref, "lost empty SDK session replaced");
        self.emit_sessions();
        Ok((client, session))
    }

    fn keep_recent(&self, session_id: &str, client: JcodeClient) {
        lock(&self.recent).insert(session_id.to_string(), (client, Instant::now()));
        let recent = Arc::clone(&self.recent);
        let expire = move || {
            std::thread::sleep(ATTACH_LINGER);
            lock(&recent).retain(|_, (_, since)| since.elapsed() < ATTACH_LINGER);
        };
        if let Err(error) = std::thread::Builder::new()
            .name("eht-jcode-linger".to_string())
            .spawn(expire)
        {
            tracing::warn!(%error, "could not expire a lingering connection");
            lock(&self.recent).remove(session_id);
        }
    }

    /// The native session holds a prompt now, so jcode keeps it by itself.
    fn prompt_sent(&self, session_id: &str) {
        lock(&self.unsent).remove(session_id);
        let recorded = self
            .sessions
            .get(session_id)
            .is_some_and(|session| session.unsent == Some(false));
        if !recorded && let Err(error) = self.sessions.set_unsent(session_id, false) {
            tracing::warn!(%error, "could not record that the session has a prompt");
        }
    }

    /// Start a turn on a worker thread. With [`TurnPrompt::Inputs`], a turn that
    /// already runs gets the inputs instead, and an empty queue starts nothing.
    #[allow(clippy::too_many_lines)]
    fn start_turn(self: &Arc<Self>, session_id: &str, prompt: TurnPrompt<'_>) -> Result<()> {
        let span = tracing::info_span!(
            parent: None,
            "jcode.sdk.turn",
            session_id,
            provider = tracing::field::Empty,
            model = tracing::field::Empty,
            turn = tracing::field::Empty,
        );
        let _entered = span.enter();
        let session_id = require_arg("sendPrompt sessionId", session_id)?;
        let mut session = self.require_session(session_id)?;
        if session.fast_mode {
            bail!(
                "Fast mode requires a per-turn service-tier API, which the jcode SDK does not expose; disable it before sending a prompt"
            );
        }
        span.record("provider", session.provider.as_str());
        span.record("model", session.model.as_deref().unwrap_or(""));

        let mut runs = lock(&self.runs);
        if self.closing.load(Ordering::Relaxed) {
            return Ok(());
        }
        if runs.contains_key(&session.id) {
            drop(runs);
            if matches!(prompt, TurnPrompt::Inputs) {
                return self.deliver_inputs(session_id);
            }
            bail!("Session {} already has a running turn", session.id);
        }
        // Before anything is claimed: an unreadable config starts no turn.
        let config = Arc::new(self.load_config(&session.workspace.path)?);
        let turn = self.turn_seq.fetch_add(1, Ordering::Relaxed) + 1;
        span.record("turn", turn);
        // Claimed together with the Session, so no other turn can take them.
        let mut text = match prompt {
            TurnPrompt::Text(text) => text.to_string(),
            TurnPrompt::Inputs => {
                let Some(text) = self.with_inputs(session_id, |queue| queue.start(turn)) else {
                    return Ok(());
                };
                text
            }
        };
        if let Err(error) = self.set_status(&session.id, SessionStatus::Running) {
            self.with_inputs(session_id, |queue| queue.unstart(turn));
            return Err(error);
        }
        let of_loop = match prompt {
            TurnPrompt::Inputs => self.with_inputs(session_id, |queue| queue.is_repetition(turn)),
            TurnPrompt::Text(_) => lock(&self.skill_runs)
                .get(&session.id)
                .is_some_and(|run| run.of_loop),
        };
        let monitor = self.with_inputs(session_id, |queue| queue.monitor_of(turn));
        let of_monitor = monitor.is_some();
        let control = Arc::new(RunControl {
            of_loop,
            monitor,
            output_generation: self.output_generation(session_id),
            ..RunControl::default()
        });
        let started_at = Instant::now();
        runs.insert(
            session.id.clone(),
            ActiveRun {
                turn,
                control: Arc::clone(&control),
                started_at,
                config: Arc::clone(&config),
            },
        );
        drop(runs);

        let mut plan_mode = lock(&self.plan_modes)
            .get(&session.id)
            .copied()
            .unwrap_or(false);
        let mode = lock(&self.modes).get(&session.id).copied();
        // A skill call goes as it was typed, so that the history shows it; the
        // skill's body goes beside it.
        let call = matches!(prompt, TurnPrompt::Inputs)
            .then(|| crate::skills::invocation(&text))
            .flatten()
            .map(|(name, args)| (name.to_string(), args.to_string()));
        if mode.or(config.modes.default) == Some(DefaultMode::PlanGoal)
            && !lock(&self.skill_runs).contains_key(&session.id)
        {
            plan_mode = true;
            // A command's output is never a goal of the user's.
            if !of_monitor {
                apply_plangoal_transform(&config, &mut session, &mut text);
            }
        }
        control.planning.store(plan_mode, Ordering::Relaxed);
        // The name of a skill is not a Magic Word of the user's.
        let prompt = match &call {
            Some((_, args)) if crate::domain::magic_words::find_magic_words(args).is_empty() => {
                text
            }
            _ if of_monitor => text,
            _ => expand_ultracode(&text),
        };
        let skill = call.map(|(name, _)| name);

        let inner = Arc::clone(self);
        let id = session.id.clone();
        let cleanup_id = session.id.clone();
        let pump_span = span.clone();
        if let Err(error) = std::thread::Builder::new()
            .name(format!("eht-jcode-turn-{turn}"))
            .spawn(move || {
                pump_span.in_scope(|| {
                    let result = drive_turn(
                        &inner,
                        &id,
                        turn,
                        &session,
                        &prompt,
                        skill.as_deref(),
                        plan_mode,
                        &control,
                        &config,
                    );
                    if let Err(error) = result
                        && inner.is_current_turn(&id, turn)
                    {
                        let native_ref = inner.session_ref(&id);
                        inner.fail_turn(&id, turn, &native_ref, &format!("{error:#}"));
                    }
                    // What came too late for this turn is the next one.
                    if let Err(error) = inner.deliver_inputs(&id) {
                        inner.emit_stream_error(&inner.session_ref(&id), format!("{error:#}"));
                    }
                });
            })
        {
            self.with_inputs(&cleanup_id, |queue| queue.unstart(turn));
            let run = lock(&self.runs).remove(&cleanup_id);
            if let Some(run) = run {
                record_turn_metrics(run.started_at);
                run.control.cancel();
            }
            if let Err(status_error) = self.set_status(&cleanup_id, SessionStatus::Idle) {
                return Err(anyhow!(error).context(format!(
                    "could not restore the Session to idle after worker spawn failure: {status_error}"
                )));
            }
            return Err(error.into());
        }
        tracing::info!("turn started");
        Ok(())
    }

    /// The `eht_workflow` handler: validate, approve, run (PR12). Approval
    /// goes through the question machinery: Yes / Yes, don't ask again /
    /// View script / No. "Don't ask again" is remembered per workflow name
    /// for the lifetime of this app process.
    /// The pre-run approval question loop; `false` declines and `None` means
    /// no answer yet. Viewing the script publishes it to the browser page and
    /// re-asks.
    fn approve_workflow(
        self: &Arc<Self>,
        session_id: &str,
        meta: &crate::workflow::WorkflowMeta,
        script: &str,
        args: &Value,
    ) -> Result<Option<bool>, String> {
        let call = format!("{EHT_WORKFLOW_TOOL} {args} {script}");
        let waiting = self.waiting_approval(session_id, &call);
        let remembered = lock(&self.workflow_approved).contains(&meta.name);
        if remembered && waiting.is_none() {
            return Ok(Some(true));
        }
        {
            let mut question_text = waiting.map_or_else(
                || {
                    format!(
                        "Run workflow '{}' ({})?",
                        meta.name,
                        if meta.description.is_empty() {
                            "no description"
                        } else {
                            &meta.description
                        }
                    )
                },
                |(question, _)| question.question,
            );
            loop {
                let answer = self.ask_approval(
                    session_id,
                    Question {
                        question: question_text.clone(),
                        options: Some(vec![
                            "Yes".to_string(),
                            "Yes, don't ask again".to_string(),
                            "View script".to_string(),
                            "No".to_string(),
                        ]),
                    },
                    None,
                    Approval {
                        call: call.clone(),
                        log: String::new(),
                        consent: false,
                    },
                )?;
                let Some(answer) = answer else {
                    return Ok(None);
                };
                match answer.trim() {
                    "Yes" => break,
                    "Yes, don't ask again" => {
                        lock(&self.workflow_approved).insert(meta.name.clone());
                        break;
                    }
                    "View script" => {
                        if let Some(server) = self.browser_server() {
                            let session_ref = self.session_ref(session_id);
                            server.publish(
                                &session_ref,
                                Page::Html(format!(
                                    "<!doctype html><meta charset=utf-8><title>{}</title><body style=\"font-family:monospace;background:#1a1b26;color:#c0caf5;padding:2em\"><h2>{}</h2><pre>{}</pre>",
                                    meta.name,
                                    meta.name,
                                    script
                                        .replace('&', "&amp;")
                                        .replace('<', "&lt;")
                                )),
                            );
                        }
                        question_text.push_str("\n\n(script shown in the browser page)");
                    }
                    _ => return Ok(Some(false)),
                }
            }
        }
        Ok(Some(true))
    }

    /// Build the engine context for one workflow run.
    fn workflow_context(
        self: &Arc<Self>,
        run: &Arc<crate::workflow::WorkflowRun>,
        workspace: &std::path::Path,
        session_id: &str,
        config: &Config,
    ) -> crate::workflow::WorkflowContext {
        // Held by every agent too: the run counts as under way while one is.
        let work = Arc::new(self.begin_work(session_id, &run.id));
        let state_dir = self.state_dir(workspace).join("state").join(session_id);
        let connect = Arc::clone(&self.connect);
        let wf_workspace = workspace.to_path_buf();
        let subagent_model = config.models.subagent.clone();
        let parent = session_id.to_string();
        let inner = Arc::clone(self);
        let config = config.clone();
        let sink = Arc::clone(&self.sink);
        let session_ref = self.session_ref(session_id);
        let gate = self.child_gate(workspace);
        let screen = session_ref.clone();
        crate::workflow::WorkflowContext {
            limits: crate::workflow::WorkflowLimits::default(),
            state_dir,
            workspace: wf_workspace.clone(),
            run_agent: Arc::new(move |prompt, spec, stall, cancelled, observer| {
                // Without a model of its own the agent runs on the one the user
                // chose for the Session, as `eht_subagent` children do.
                let spec = spec
                    .cloned()
                    .or_else(|| subagent_model.clone())
                    .or_else(|| {
                        let model = inner.sessions.get(&parent)?.model?;
                        Some(ModelSpec {
                            model,
                            effort: None,
                        })
                    });
                let spec = spec.as_ref();
                let client = connect().map_err(|e| e.to_string())?;
                let mut models = ChildModels {
                    inner: &inner,
                    client: &client,
                    config: &config,
                    primary: spec.cloned(),
                    task: prompt,
                    screen: &screen,
                    who: "Workflow agent",
                    gate: &gate,
                    state: None,
                    effort_sent: false,
                };
                let fallback = (!ChildModels::list(&config).is_empty())
                    .then_some(&mut models as &mut dyn crate::subagent::ChildFallback);
                let outcome = crate::subagent::run_child_session(
                    &client,
                    Some(wf_workspace.to_string_lossy().into_owned()),
                    spec.map(|spec| spec.model.as_str()),
                    spec.and_then(|spec| spec.effort),
                    fallback,
                    prompt,
                    false,
                    &gate,
                    stall,
                    cancelled,
                    observer,
                    &work,
                )?;
                if outcome.cancelled {
                    return Err("agent cancelled".to_string());
                }
                Ok(outcome.text)
            }),
            emit: Arc::new(move |event, payload| {
                sink.emit(
                    event,
                    json!({
                        "sessionRef": session_ref,
                        "data": payload,
                    }),
                );
            }),
            run: Arc::clone(run),
        }
    }

    /// Enter child work of `session_id` in the loop's ledger.
    fn begin_work(&self, session_id: &str, work: &str) -> crate::loop_run::Work {
        let typed = lock(&self.runs)
            .get(session_id)
            .is_some_and(|run| !run.control.of_loop);
        self.loop_ledger.begin(session_id, work, typed)
    }

    /// [`Inner::require_trust`] for right before a child session is created.
    fn child_gate(
        &self,
        workspace: &std::path::Path,
    ) -> impl Fn() -> Result<(), String> + Send + Sync + use<> {
        let state_root = self.state_root.clone();
        let config_dir = self.config_dir.clone();
        let workspace = workspace.to_path_buf();
        move || {
            crate::trust::require(&state_root, config_dir.as_deref(), &workspace)
                .map_err(|error| format!("{error:#}"))
        }
    }

    /// Run the engine to completion on the calling thread; the report is
    /// already recorded in the run entry by the engine itself.
    fn execute_workflow(
        self: &Arc<Self>,
        run: &Arc<crate::workflow::WorkflowRun>,
        meta: &crate::workflow::WorkflowMeta,
        cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
        config: &Config,
    ) -> Result<Value, String> {
        // The entry keeps the original source so `s` saves a loadable file;
        // the engine gets the rewritten form fresh from validation.
        let (rewritten, _) = crate::workflow::validate_script(&run.script)?;
        let context =
            self.workflow_context(run, &run.workspace.clone(), &run.session_id.clone(), config);
        let report =
            crate::workflow::run_script(&rewritten, &run.args.clone(), context, meta, cancelled)?;
        if report.large {
            self.sink.emit(
                "workflow.warning",
                json!({
                    "sessionRef": self.session_ref(&run.session_id),
                    "message": format!(
                        "Large workflow: {} agents dispatched (threshold 25)",
                        report.agents_dispatched
                    ),
                }),
            );
        }
        let mut result = json!({
            "ok": true,
            "outcome": report.outcome,
            "agents": report.agents_dispatched,
            "replayed": report.agents_replayed,
        });
        // The script only sees `null`; the model must not take it for untouched.
        let partial: Vec<String> = run
            .view()
            .agents
            .into_iter()
            .filter_map(|agent| agent.error)
            .filter(|error| error.starts_with(crate::subagent::PARTIAL_PROGRESS))
            .collect();
        if !partial.is_empty() {
            result["partial"] = json!(partial);
        }
        Ok(result)
    }

    fn run_workflow_tool(
        self: &Arc<Self>,
        session_id: &str,
        script: &str,
        args: &Value,
    ) -> Result<Value, String> {
        let (_, meta) = crate::workflow::validate_script(script)?;
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| format!("no Session with id {session_id}"))?;
        let config = self
            .config_for(session_id, &session.workspace.path)
            .map_err(|error| format!("eht_workflow: {error:#}"))?;
        match self.approve_workflow(session_id, &meta, script, args)? {
            None => return Ok(json!(no_answer_yet(EHT_WORKFLOW_TOOL))),
            Some(false) => return Ok(json!({"ok": false, "declined": true})),
            Some(true) => {}
        }
        let run = crate::workflow::WorkflowRun::new(
            uuid::Uuid::new_v4().to_string(),
            meta.name.clone(),
            script.to_string(),
            args.clone(),
            session.workspace.path.clone(),
            session_id.to_string(),
        );
        lock(&self.workflows).insert(run.id.clone(), Arc::clone(&run));
        let control_cancelled = {
            let runs = lock(&self.runs);
            runs.get(session_id).map(|run| Arc::clone(&run.control))
        };
        let cancelled: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            control_cancelled
                .as_ref()
                .is_some_and(|control| control.is_cancelled())
        });
        self.execute_workflow(&run, &meta, cancelled, &config)
    }

    /// Snapshots of every workflow run for the `/workflows` TUI view.
    #[must_use]
    pub fn workflow_views(&self) -> Vec<crate::workflow::WorkflowRunView> {
        crate::workflow::registry_views(&self.workflows)
    }

    /// `p`: pause a running run, resume a paused one, or re-run a stopped or
    /// failed one (the resume ledger replays finished agents). Returns the
    /// resulting status label.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs or runs in a state `p` cannot move.
    pub fn workflow_toggle_pause(self: &Arc<Self>, run_id: &str) -> Result<&'static str, String> {
        use std::sync::atomic::Ordering;
        let run = lock(&self.workflows)
            .get(run_id)
            .cloned()
            .ok_or_else(|| format!("no workflow run {run_id}"))?;
        match run.status() {
            crate::workflow::WorkflowRunStatus::Running => {
                run.pause.store(true, Ordering::Relaxed);
                run.set_status(crate::workflow::WorkflowRunStatus::Paused);
                Ok("paused")
            }
            crate::workflow::WorkflowRunStatus::Paused => {
                run.pause.store(false, Ordering::Relaxed);
                run.set_status(crate::workflow::WorkflowRunStatus::Running);
                Ok("running")
            }
            crate::workflow::WorkflowRunStatus::Stopped
            | crate::workflow::WorkflowRunStatus::Failed => {
                // A re-run is a new request: the files as they are now.
                let config = self
                    .load_config(&run.workspace)
                    .map_err(|error| format!("{error:#}"))?;
                run.pause.store(false, Ordering::Relaxed);
                run.stop.store(false, Ordering::Relaxed);
                run.set_status(crate::workflow::WorkflowRunStatus::Running);
                let app = Arc::clone(self);
                let meta = crate::workflow::WorkflowMeta {
                    name: run.name.clone(),
                    description: String::new(),
                };
                std::thread::spawn(move || {
                    let cancelled = Arc::new(|| false);
                    if let Err(error) = app.execute_workflow(&run, &meta, cancelled, &config) {
                        tracing::warn!("workflow resume failed: {error}");
                    }
                });
                Ok("running")
            }
            crate::workflow::WorkflowRunStatus::Done => {
                Err("workflow is done; nothing to resume".to_string())
            }
        }
    }

    /// `x` on the run: stop the whole workflow.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs.
    pub fn workflow_stop_run(&self, run_id: &str) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        let run = lock(&self.workflows)
            .get(run_id)
            .cloned()
            .ok_or_else(|| format!("no workflow run {run_id}"))?;
        // In this order, so that no paused agent starts in between.
        run.stop.store(true, Ordering::Relaxed);
        run.pause.store(false, Ordering::Release);
        Ok(())
    }

    /// `x` on an agent: stop it permanently, without retries.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs or agents.
    pub fn workflow_stop_agent(&self, run_id: &str, seq: usize) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        let run = lock(&self.workflows)
            .get(run_id)
            .cloned()
            .ok_or_else(|| format!("no workflow run {run_id}"))?;
        let control = run
            .agent_control(seq)
            .ok_or_else(|| format!("no agent {seq} in run {run_id}"))?;
        control.cancel.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// `r`: restart the selected agent — its in-flight attempt is cancelled
    /// and rerun fresh, without consuming the retry budget.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs or agents.
    pub fn workflow_restart_agent(&self, run_id: &str, seq: usize) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        let run = lock(&self.workflows)
            .get(run_id)
            .cloned()
            .ok_or_else(|| format!("no workflow run {run_id}"))?;
        let control = run
            .agent_control(seq)
            .ok_or_else(|| format!("no agent {seq} in run {run_id}"))?;
        control.restart.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// `s`: save the run's script as a reusable workflow file in the user's
    /// `~/.config/eht/workflows/` directory; returns the path written.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs, invalid names, or write failures.
    pub fn workflow_save(&self, run_id: &str) -> Result<std::path::PathBuf, String> {
        let run = lock(&self.workflows)
            .get(run_id)
            .cloned()
            .ok_or_else(|| format!("no workflow run {run_id}"))?;
        if run.name.is_empty()
            || run
                .name
                .chars()
                .any(|ch| ch == '/' || ch == '\\' || ch == '\0')
        {
            return Err(format!("workflow name {:?} cannot be a file", run.name));
        }
        let dir = self
            .config_dir
            .as_deref()
            .ok_or("no home directory to save the workflow in")?
            .join("workflows");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        let path = dir.join(format!("{}.js", run.name));
        std::fs::write(&path, &run.script)
            .map_err(|e| format!("could not write {}: {e}", path.display()))?;
        Ok(path)
    }

    /// One Jev classification for a run about to start; `None` keeps the
    /// session default. Reads `OPENROUTER_API_KEY`; absent key or any failure
    /// disables routing silently — the run must never depend on it.
    fn route_models(cfg: &Config, goal: &str, count: &dyn Fn(u64)) -> Option<(ModelSpec, String)> {
        let candidates = cfg.routing.candidates.as_ref()?;
        if candidates.is_empty() {
            return None;
        }
        let key = std::env::var("OPENROUTER_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())?;
        let jev = cfg
            .routing
            .jev
            .as_deref()
            .unwrap_or(crate::routing::DEFAULT_JEV_MODEL);
        // Jev sees `id:effort`, so one id may be offered at several efforts.
        let labels: Vec<String> = candidates.iter().map(ModelSpec::to_string).collect();
        match crate::routing::decide(&key, jev, goal, &labels, count) {
            Ok(decision) => {
                let picked = labels.iter().position(|label| *label == decision.model)?;
                Some((candidates[picked].clone(), decision.reason))
            }
            Err(error) => {
                tracing::warn!("{error}");
                None
            }
        }
    }

    /// The advisor (PR9): a read-only child session on `models.advisor`,
    /// invoked before plan approval and before completion. Every failure is
    /// swallowed into `None` — the advisor never blocks the main flow — and
    /// named on screen once (`report_advisor`).
    fn advisor_opinion(
        self: &Arc<Self>,
        session_id: &str,
        workspace: &std::path::Path,
        session_ref: &str,
        subject: &str,
        content: &str,
    ) -> Option<String> {
        let cfg = match self
            .require_trust(workspace)
            .and_then(|()| self.config_for(session_id, workspace))
        {
            Ok(cfg) => cfg,
            Err(error) => {
                self.emit_stream_error(session_ref, format!("{error:#}"));
                return None;
            }
        };
        let spec = cfg.models.advisor.as_ref()?;
        let prompt = format!(
            "You are a read-only advisor reviewing {subject}. Give a short, concrete assessment: \
             risks, gaps, and whether it is sound. Do not write code.\n\n{content}"
        );
        let work = self.begin_work(session_id, &uuid::Uuid::new_v4().to_string());
        let outcome = (self.connect)()
            .map_err(|error| format!("{error:#}"))
            .and_then(|client| {
                crate::subagent::run_child_session(
                    &client,
                    Some(workspace.to_string_lossy().into_owned()),
                    Some(&spec.model),
                    spec.effort,
                    None,
                    &prompt,
                    true,
                    &self.child_gate(workspace),
                    std::time::Duration::from_mins(5),
                    &|| false,
                    &|_| {},
                    &work,
                )
            });
        let text = self.report_advisor(session_id, session_ref, spec, outcome)?;
        let text: String = text.chars().take(4096).collect();
        self.sink.emit(
            "tool.advisor",
            json!({
                "sessionRef": session_ref,
                "subject": subject,
                "opinion": text,
            }),
        );
        Some(text)
    }

    /// The `eht_subagent` handler: child session in the same workspace with
    /// the configured subagent model, cancelled with the parent turn (PR8).
    fn run_subagent_task(self: &Arc<Self>, session_id: &str, task: &str) -> Result<Value, String> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| format!("eht_subagent: unknown session {session_id}"))?;
        let cfg = self
            .config_for(session_id, &session.workspace.path)
            .map_err(|error| format!("eht_subagent: {error:#}"))?;
        let (model, effort) = match &cfg.models.subagent {
            Some(spec) => (Some(spec.model.clone()), spec.effort),
            // Without a model of its own the child is on jcode's default, so
            // an effort routed to the parent's model is not for it.
            None => (
                session.model.clone(),
                session.model.as_ref().and(session.model_effort),
            ),
        };
        let client = (self.connect)().map_err(|e| format!("eht_subagent: {e:#}"))?;
        let control = lock(&self.runs)
            .get(session_id)
            .map(|run| Arc::clone(&run.control));
        let parent_cancelled = move || {
            control
                .as_ref()
                .is_some_and(|control| control.is_cancelled())
        };
        self.sink.emit(
            "tool.subagent",
            json!({
                "sessionRef": session.native_ref,
                "task": task,
            }),
        );
        let gate = self.child_gate(&session.workspace.path);
        let mut models = ChildModels {
            inner: self,
            client: &client,
            config: &cfg,
            primary: model.clone().map(|model| ModelSpec { model, effort }),
            task,
            screen: &session.native_ref,
            who: "Subagent",
            gate: &gate,
            state: None,
            effort_sent: false,
        };
        let fallback = (!ChildModels::list(&cfg).is_empty())
            .then_some(&mut models as &mut dyn crate::subagent::ChildFallback);
        let work = self.begin_work(session_id, &uuid::Uuid::new_v4().to_string());
        let outcome = crate::subagent::run_subagent(
            &client,
            Some(session.workspace.path.to_string_lossy().into_owned()),
            model.as_deref(),
            effort,
            fallback,
            task,
            &self.subagent_slots,
            &gate,
            &parent_cancelled,
            &work,
        )?;
        if outcome.cancelled {
            return Err(format!(
                "the subagent was cancelled before finishing; partial report:\n{}",
                outcome.text.chars().take(8192).collect::<String>()
            ));
        }
        Ok(json!({
            "ok": true,
            "report": outcome.text,
        }))
    }

    /// The `eht_spec` handler: gate check, verify/render, then the user
    /// review through the question machinery. Approved returns the receipt;
    /// anything else is revision feedback the model reads as the tool error.
    fn present_spec(
        self: &Arc<Self>,
        session_id: &str,
        input: &crate::spec_review::SpecInput,
    ) -> Result<Value, String> {
        use crate::spec_review::{EHT_SPEC_TOOL, SpecLanguage, base64_encode, verify};

        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| format!("eht_spec: unknown session {session_id}"))?;
        let cfg = self
            .config_for(session_id, &session.workspace.path)
            .map_err(|error| format!("eht_spec: {error:#}"))?;
        let enabled = match input.language {
            SpecLanguage::Quint => cfg.modes.quint.unwrap_or(false),
            SpecLanguage::Alloy => cfg.modes.alloy.unwrap_or(false),
        };
        if !enabled {
            return Err(format!(
                "eht_spec: {:?} specs are not enabled (modes.{} in config.yaml);                  do not submit one — present the plan directly",
                input.language,
                match input.language {
                    SpecLanguage::Quint => "quint",
                    SpecLanguage::Alloy => "alloy",
                }
            ));
        }

        let call = format!("{EHT_SPEC_TOOL} {input:?}");
        let (question, png, log) = if let Some((question, log)) =
            self.waiting_approval(session_id, &call)
        {
            (question, None, log)
        } else {
            let review = verify(input.language, &input.source)?;
            let png = review.png.as_ref().map(|bytes| base64_encode(bytes));
            let spec_ref = format!("{:?}", input.language).to_lowercase();
            let session_ref = session.native_ref.clone();
            let mut payload = json!({
                "sessionRef": session_ref,
                "language": spec_ref,
                "summary": input.summary,
                "log": review.log,
            });
            if let Some(server) = self.browser_server() {
                payload["browserUrl"] = json!(server.card_url(&session_ref));
            }
            self.sink.emit("tool.spec", payload);

            let question_text = match input.language {
                SpecLanguage::Quint => format!(
                    "Approve this Quint specification of the plan?\n\n{}\n\n                 The diagram shows the verified state machine. Choose Approve,                  or type what must change.",
                    input.summary
                ),
                // Alloy has no state-machine diagram (ADR-0019): the source is
                // the review artifact, inlined for the browser page.
                SpecLanguage::Alloy => format!(
                    "Approve this Alloy specification of the plan?\n\n{}\n\n```\n{}\n```\n\n                 Choose Approve, or type what must change.",
                    input.summary,
                    input.source.chars().take(8192).collect::<String>()
                ),
            };
            let question = Question {
                question: question_text,
                options: Some(vec!["Approve".to_string()]),
            };
            (question, png, review.log)
        };
        let approval = Approval {
            call,
            log: log.clone(),
            consent: false,
        };
        let Some(answer) = self.ask_approval(session_id, question, png, approval)? else {
            return Ok(json!(no_answer_yet(EHT_SPEC_TOOL)));
        };
        if answer.trim() == "Approve" {
            Ok(json!({
                "ok": true,
                "approved": true,
                "log": log,
            }))
        } else {
            Err(format!(
                "The user requested changes to the spec: {answer}\n\
                 Revise the spec and resubmit with eht_spec."
            ))
        }
    }

    /// The `eht_plan` handler: show the plan, then block on the user's
    /// verdict through the same continuation-safe question machinery as
    /// `eht_question`. Picking an option approves the plan for execution;
    /// free text goes back to the model as revision feedback.
    fn present_plan(
        self: &Arc<Self>,
        session_id: &str,
        proposal: PlanProposal,
    ) -> Result<Value, String> {
        let call = format!("{} {proposal:?}", plan_mode::EHT_PLAN_TOOL);
        let question = if let Some((question, _)) = self.waiting_approval(session_id, &call) {
            question
        } else {
            let session_ref = self.session_ref(session_id);
            if let Some(server) = self.browser_server() {
                server.publish(
                    &session_ref,
                    Page::Html(plan_document(&proposal.title, &proposal.html)),
                );
            }
            let browser_url = self
                .browser_server()
                .map(|server| server.card_url(&session_ref));
            self.sink.emit(
                "tool.plan",
                json!({
                    "sessionRef": session_ref,
                    "title": proposal.title,
                    "html": proposal.html,
                    "options": proposal.options,
                    "browserUrl": browser_url,
                }),
            );
            let mut question_text = format!("Plan: {} — approve?", proposal.title);
            if let Some(session) = self.sessions.get(session_id)
                && let Some(opinion) = self.advisor_opinion(
                    session_id,
                    &session.workspace.path,
                    &session.native_ref,
                    "the plan the user is about to approve",
                    &format!("{}\n\n{}", proposal.title, proposal.html),
                )
            {
                use std::fmt::Write as _;
                let _ = write!(question_text, "\n\nAdvisor (reference only):\n{opinion}");
            }
            Question {
                question: question_text,
                options: Some(proposal.options.clone()),
            }
        };
        let approval = Approval {
            call,
            log: String::new(),
            consent: false,
        };
        let Some(answer) = self.ask_approval(session_id, question, None, approval)? else {
            return Ok(json!(no_answer_yet(plan_mode::EHT_PLAN_TOOL)));
        };
        let picked = proposal
            .options
            .iter()
            .position(|option| *option == answer.trim());
        match picked {
            Some(index) => {
                let choice = u8::try_from(index + 1).unwrap_or(1);
                let label = proposal.options[index].clone();
                lock(&self.plan_approvals).insert(
                    session_id.to_string(),
                    PlanApproval {
                        title: proposal.title,
                        html: proposal.html,
                        label: label.clone(),
                    },
                );
                Ok(json!({
                    "ok": true,
                    "approved": true,
                    "choice": choice,
                    "label": label,
                }))
            }
            None => Ok(json!({
                "ok": true,
                "approved": false,
                "feedback": answer,
            })),
        }
    }

    fn emit_skill_state(&self, session_id: &str, run: &RunState) {
        let phase = *lock(&run.phase);
        self.sink.emit(
            "skill.state",
            json!({
                "sessionId": session_id,
                "sessionRef": self.session_ref(session_id),
                "phase": match phase {
                    RunPhase::Active => "active",
                    RunPhase::Done => "done",
                    RunPhase::Blocked => "blocked",
                },
                "steps": run.steps.load(Ordering::Relaxed),
            }),
        );
    }

    /// SKILL.state stepping at a turn's `Done` chunk. Returns true when the
    /// pump must keep going, with the message it then sent: a nudge for a
    /// missing update, or the cleared next step carrying only (P, Sigma, O).
    fn skill_step(
        &self,
        session_id: &str,
        control: &RunControl,
        client: &JcodeClient,
        native_ref: &str,
        turn_text: &str,
    ) -> Option<String> {
        let run = lock(&self.skill_runs).get(session_id).cloned()?;
        if *lock(&run.phase) != RunPhase::Active {
            return None;
        }
        // The next step is a new turn.
        if let Some(session) = self.sessions.get(session_id)
            && let Err(error) = self.require_trust(&session.workspace.path)
        {
            *lock(&run.phase) = RunPhase::Blocked;
            self.emit_stream_error(native_ref, format!("{error:#}"));
            self.emit_skill_state(session_id, &run);
            return None;
        }
        let updated = *lock(&run.updated_this_turn);
        if !updated {
            let retries = run.retries.fetch_add(1, Ordering::Relaxed) + 1;
            if retries >= crate::skill_state::MAX_RETRIES {
                *lock(&run.phase) = RunPhase::Blocked;
                self.emit_skill_state(session_id, &run);
                return None;
            }
            return control
                .send_step(crate::skill_state::STEP_NUDGE)
                .unwrap_or(false)
                .then(|| crate::skill_state::STEP_NUDGE.to_string());
        }
        *lock(&run.updated_this_turn) = false;
        let status = lock(&run.last_status)
            .take()
            .unwrap_or(StepStatus::Continue);
        match status {
            StepStatus::Done => {
                *lock(&run.phase) = RunPhase::Done;
                self.emit_skill_state(session_id, &run);
                None
            }
            StepStatus::Blocked => {
                *lock(&run.phase) = RunPhase::Blocked;
                self.emit_skill_state(session_id, &run);
                None
            }
            StepStatus::Continue => {
                let steps = run.steps.fetch_add(1, Ordering::Relaxed) + 1;
                if steps >= crate::skill_state::MAX_STEPS {
                    *lock(&run.phase) = RunPhase::Blocked;
                    self.emit_skill_state(session_id, &run);
                    return None;
                }
                // Reasoning is discarded before the next step: only the fresh
                // (P, Sigma, O) triple is ever sent.
                if let Err(error) = client.clear(native_ref) {
                    tracing::error!(%error, "could not clear the SDK history for a skill step");
                    *lock(&run.phase) = RunPhase::Blocked;
                    self.emit_skill_state(session_id, &run);
                    return None;
                }
                let state = match run.store.state() {
                    Ok(state) => state,
                    Err(error) => {
                        tracing::error!(%error, "could not read the skill state");
                        *lock(&run.phase) = RunPhase::Blocked;
                        self.emit_skill_state(session_id, &run);
                        return None;
                    }
                };
                let observation = format!("Final response of the previous turn:\n{turn_text}");
                let prompt = step_prompt(run.store.spec(), &state, &observation);
                self.emit_skill_state(session_id, &run);
                control
                    .send_step(&prompt)
                    .unwrap_or(false)
                    .then_some(prompt)
            }
        }
    }

    /// The Session runs again once no other question of it is open.
    fn stop_waiting(&self, answered: &PendingQuestion) -> Result<()> {
        // A turn that ends sets the final status under the same lock.
        let _runs = lock(&self.runs);
        let still_waiting = lock(&self.pending).values().any(|other| {
            other.session_id == answered.session_id
                && other.request_id != answered.request_id
                && !other.answer.is_answered()
        });
        let waiting = self
            .sessions
            .get(&answered.session_id)
            .is_some_and(|session| session.status == SessionStatus::WaitingForInput);
        if waiting && !still_waiting {
            self.set_status(&answered.session_id, SessionStatus::Running)?;
        }
        Ok(())
    }

    fn emit_answered(&self, pending: &PendingQuestion) {
        self.sink.emit(
            "tool.question.answered",
            json!({
                "requestId": pending.request_id,
                "sessionId": pending.session_id,
                "sessionRef": pending.session_ref,
            }),
        );
    }

    /// Shared by the TUI action and the terminal-browser POST handler.
    fn answer_question(&self, request_id: &str, answer: &str) -> Result<(), String> {
        let pending = lock(&self.pending).get(request_id).cloned();
        let Some(pending) = pending else {
            return Err(format!("Unknown question: {request_id}"));
        };
        if pending.answer.is_answered() {
            return Err(format!("Question already answered: {request_id}"));
        }
        if let Some(permission) = &pending.permission {
            return self.answer_permission(&pending, permission, answer);
        }
        if let Err(error) = self.stop_waiting(&pending) {
            lock(&self.pending).remove(request_id);
            self.reject_pending_question(&pending);
            return Err(error.to_string());
        }
        if !pending.answer.complete(Ok(answer.to_string())) {
            return Err(format!("Question already answered: {request_id}"));
        }
        self.emit_answered(&pending);
        Ok(())
    }

    /// The sidebar shape of `sessions`, with what the config files say now.
    /// Reads them without `runs`, which callers of `emit_sessions` may hold.
    fn session_views(&self, sessions: Vec<Session>) -> Vec<SessionView> {
        let mut configs = HashMap::new();
        sessions
            .into_iter()
            .map(|session| {
                let config = configs
                    .entry(session.workspace.path.clone())
                    .or_insert_with_key(|path| self.load_config(path).ok());
                let mode = lock(&self.modes).get(&session.id).copied().or_else(|| {
                    config
                        .as_ref()
                        .map(|config| config.modes.default.unwrap_or_default())
                });
                SessionView {
                    mode: mode.map(|mode| mode.as_str().to_string()),
                    config_effort: config
                        .as_ref()
                        .and_then(|config| config.models.reasoning_effort),
                    ..SessionView::from(session)
                }
            })
            .collect()
    }

    fn emit_sessions(&self) {
        let views = self.session_views(self.sessions.list());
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

    fn session_ref(&self, session_id: &str) -> String {
        self.sessions
            .get(session_id)
            .map_or_else(String::new, |session| session.native_ref)
    }

    /// Waits for an answer in bounded SDK callback slices so the model can
    /// re-enter the same pending question before jcode expires its callback.
    fn ask_question(self: &Arc<Self>, session_id: &str, q: Question) -> Result<String, String> {
        let wait = *lock(&self.question_wait);
        self.ask_question_with_timeout(session_id, q, wait)
    }

    /// The terminal-browser page server, started on first use. `None` when the
    /// loopback port cannot bind; the TUI modal is the fallback then.
    fn browser_server(self: &Arc<Self>) -> Option<Arc<BrowserServer>> {
        self.browser_once
            .get_or_init(|| {
                let weak = Arc::downgrade(self);
                let answer = Arc::new(move |request_id: &str, text: &str| {
                    let inner = weak
                        .upgrade()
                        .ok_or_else(|| "app is shutting down".to_string())?;
                    inner.answer_question(request_id, text)
                })
                    as Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;
                BrowserServer::start(answer)
            })
            .clone()
    }

    fn ask_question_with_timeout(
        self: &Arc<Self>,
        session_id: &str,
        q: Question,
        timeout: Duration,
    ) -> Result<String, String> {
        let answer = self.ask_question_inner(session_id, q, timeout, None, None)?;
        Ok(answer.unwrap_or_else(|| no_answer_yet(tools::EHT_QUESTION_TOOL)))
    }

    /// Ask on behalf of a tool call; `None` means no answer yet, and the model
    /// must repeat the call.
    fn ask_approval(
        self: &Arc<Self>,
        session_id: &str,
        q: Question,
        image_png: Option<String>,
        approval: Approval,
    ) -> Result<Option<String>, String> {
        let wait = *lock(&self.question_wait);
        self.ask_question_inner(session_id, q, wait, image_png, Some(approval))
    }

    /// What an earlier, identical tool call asked, with its log. The question
    /// may be answered already.
    fn waiting_approval(&self, session_id: &str, call: &str) -> Option<(Question, String)> {
        lock(&self.pending).values().find_map(|pending| {
            let approval = pending.approval.as_ref()?;
            (pending.session_id == session_id && approval.call == call).then(|| {
                let question = Question {
                    question: pending.question.clone(),
                    options: pending.options.clone(),
                };
                (question, approval.log.clone())
            })
        })
    }

    /// Returns `None` when `timeout` passes first; the question stays open.
    /// `image_png` is a base64 review PNG shown above the question in the
    /// browser (PR6); ordinary questions pass `None`.
    fn ask_question_inner(
        self: &Arc<Self>,
        session_id: &str,
        q: Question,
        timeout: Duration,
        image_png: Option<String>,
        approval: Option<Approval>,
    ) -> Result<Option<String>, String> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| format!("eht_question: unknown session {session_id}"))?;
        let question = q.question;
        let options = q.options;
        // An interrupt marks the run first and then withdraws what is open, so
        // a call that was still on its way must not ask any more.
        let runs = lock(&self.runs);
        if runs
            .get(session_id)
            .is_some_and(|run| run.control.is_cancelled())
        {
            return Err("eht_question: cancelled".to_string());
        }
        let (pending, created) = {
            let mut questions = lock(&self.pending);
            if let Some(existing) = questions
                .values()
                .find(|pending| pending.session_id == session_id && pending.permission.is_none())
            {
                let consent = |approval: &Option<Approval>| {
                    approval.as_ref().is_some_and(|approval| approval.consent)
                };
                // No other call may take up what was asked for consent.
                if existing.question != question
                    || existing.options != options
                    || consent(&existing.approval) != consent(&approval)
                {
                    return Err(
                        "eht_question: repeat the pending question with identical arguments"
                            .to_string(),
                    );
                }
                (existing.clone(), false)
            } else {
                let pending = PendingQuestion {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    session_id: session_id.to_string(),
                    session_ref: session.native_ref,
                    image_png,
                    question: question.clone(),
                    options: options.clone(),
                    answer: Arc::default(),
                    permission: None,
                    approval,
                };
                questions.insert(pending.request_id.clone(), pending.clone());
                (pending, true)
            }
        };

        if created {
            if let Err(error) = self.set_status(session_id, SessionStatus::WaitingForInput) {
                lock(&self.pending).remove(&pending.request_id);
                return Err(error.to_string());
            }
            let mut payload = question_payload(
                &pending.request_id,
                session_id,
                &pending.session_ref,
                &pending.question,
                pending.options.as_ref(),
            );
            if pending.approval.as_ref().is_some_and(|a| a.consent) {
                payload["permission"] = json!(true);
            } else if let Some(server) = self.browser_server() {
                server.publish(
                    &pending.request_id,
                    Page::Question {
                        image_png: pending.image_png.clone(),
                        question: pending.question.clone(),
                        options: pending.options.clone(),
                    },
                );
                payload["browserUrl"] = json!(server.question_url(&pending.request_id));
            }
            self.sink.emit("tool.question", payload);
        }
        drop(runs);

        match pending.answer.wait_timeout(timeout) {
            Some(result) => {
                lock(&self.pending).remove(&pending.request_id);
                if let Some(Some(server)) = self.browser_once.get() {
                    server.retract(&pending.request_id);
                }
                result.map(Some)
            }
            None => Ok(None),
        }
    }

    fn reject_pending_question(&self, pending: &PendingQuestion) {
        if let Some(Some(server)) = self.browser_once.get() {
            server.retract(&pending.request_id);
        }
        pending
            .answer
            .complete(Err("eht_question: cancelled".to_string()));
        self.sink.emit(
            "tool.question.cancelled",
            json!({
                "requestId": pending.request_id,
                "sessionId": pending.session_id,
                "sessionRef": pending.session_ref,
            }),
        );
    }

    fn cancel_questions_for_session(&self, session_id: &str, status: SessionStatus) -> usize {
        // Neither the end of the turn nor a new permission request may come
        // between the steps.
        let _runs = lock(&self.runs);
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

    #[expect(
        clippy::too_many_arguments,
        reason = "the hook contract needs the workspace and the hook config next to the call"
    )]
    #[allow(clippy::needless_pass_by_value)]
    fn execute_custom_tool(
        &self,
        client: &JcodeClient,
        expected_session: &str,
        tools: &[EhtTool],
        session_id: &str,
        call_id: &str,
        name: &str,
        input: Value,
        hooks: &config::HooksConfig,
        cwd: &std::path::Path,
        // The card jcode's events gave this call, which eht's result then
        // updates. Without one eht's card goes under the request's own id.
        card: Option<String>,
    ) -> Result<()> {
        let started_at = Instant::now();
        let mut block = ToolBlock::new(card.unwrap_or_else(|| call_id.into()), name.into());
        block.set_custom_input(&input);
        self.emit_tool(expected_session, &block);
        let span = tracing::info_span!(
            "jcode.sdk.tool_call",
            session_ref = %session_id,
            call_id,
            tool = name,
        );
        TOOL_CALLS.add(1, &[]);
        // PR11 hooks: the pre_tool gate chain runs first; a block becomes the
        // tool error without touching the handler, mirroring jcode's contract.
        let sink = Arc::clone(&self.sink);
        let session_ref = expected_session.to_owned();
        let report_hook = move |hook_name: &str, reason: &str| {
            sink.emit(
                "tool.hook",
                json!({"sessionRef": session_ref, "name": hook_name, "reason": reason}),
            );
        };
        let gate = crate::hooks::run_gates_reporting(
            &hooks.pre_tool.lines(),
            name,
            &input,
            session_id,
            cwd,
            Duration::from_millis(hooks.pre_tool_timeout_ms.unwrap_or(5000)),
            &report_hook,
        );
        let result = span.in_scope(|| match gate {
            crate::hooks::GateOutcome::Block { reason } => {
                crate::hooks::spawn_observers_reporting(
                    &hooks.post_tool.lines(),
                    name,
                    &input,
                    session_id,
                    cwd,
                    "error",
                    report_hook,
                );
                Err(reason)
            }
            crate::hooks::GateOutcome::Allow { input, context } => {
                let observer_input = input.clone();
                let verdict = if session_id != expected_session {
                    Err(format!(
                        "custom tool call for unexpected session {session_id}"
                    ))
                } else if let Some(tool) = tools.iter().find(|tool| tool.name == name) {
                    (tool.handler)(input)
                } else {
                    Err(format!("unknown EHT custom tool: {name}"))
                };
                crate::hooks::spawn_observers_reporting(
                    &hooks.post_tool.lines(),
                    name,
                    &observer_input,
                    session_id,
                    cwd,
                    if verdict.is_ok() { "ok" } else { "error" },
                    report_hook,
                );
                // `[pre_tool context]` additions append to a successful object
                // result, exactly like jcode's contract; non-object results are
                // passed through untouched.
                match (verdict, context.is_empty()) {
                    (Ok(mut output), false) if output.is_object() => {
                        output["pre_tool_context"] = json!(context);
                        Ok(output)
                    }
                    (other, _) => other,
                }
            }
        });
        TOOL_DURATION.record(started_at.elapsed().as_secs_f64(), &[]);
        let (output, error) = match result {
            Ok(output) => (output.to_string(), None),
            Err(error) => (String::new(), Some(error)),
        };
        block.append_output(&output);
        block.finish(error.as_deref());
        self.emit_tool(expected_session, &block);
        client.submit_tool_result(session_id, call_id, &output, error)?;
        Ok(())
    }

    /// Consumes one session's SDK event stream on the turn's worker thread.
    /// In `AdoptedDaemon` mode, only the turn the daemon started is consumed: the run
    /// stays for the message that follows. Else the run ends with the turn, and
    /// `feed` is kept to listen on when it ended well.
    #[expect(
        clippy::too_many_arguments,
        reason = "the event pump consumes one turn's complete SDK context"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "all turn event transitions stay together in stream order"
    )]
    fn pump(
        self: &Arc<Self>,
        session_id: &str,
        turn: u64,
        control: &RunControl,
        client: &JcodeClient,
        native_ref: &str,
        feed: &mut Option<Feed>,
        mut early_events: VecDeque<ApiEvent>,
        tools: &[EhtTool],
        config: &Config,
        hook_cwd: &std::path::Path,
        mut fallback: Option<Fallback>,
        mut mode: PumpMode,
    ) {
        let of_daemon = matches!(mode, PumpMode::AdoptedDaemon { .. });
        let mut settled = false;
        let mut emitted_user_output = false;
        let mut accumulator = TurnAccumulator::default();
        // Custom tool calls to run, with the time jcode asked.
        let mut calls: VecDeque<(String, String, String, Value, Instant)> = VecDeque::new();
        while let Some(events) = feed.as_ref() {
            if !self.is_current_turn(session_id, turn) {
                break;
            }
            if control.cancellation_expired() {
                settled = self.fail_turn(
                    session_id,
                    turn,
                    native_ref,
                    "jcode did not stop the Session before the cancellation deadline",
                );
                break;
            }
            // A call runs once it is known whether jcode shows it: eht reads
            // no events while the tool runs, which can wait for the person.
            if let Some((_, _, name, _, asked)) = calls.front()
                && let Some(card) = accumulator
                    .claim_custom_call(name)
                    .or_else(|| (Instant::elapsed(asked) >= CARD_WAIT).then_some(None))
                && let Some((tool_session, call_id, name, input, _)) = calls.pop_front()
            {
                if let Err(error) = self.execute_custom_tool(
                    client,
                    native_ref,
                    tools,
                    &tool_session,
                    &call_id,
                    &name,
                    input,
                    &config.hooks,
                    hook_cwd,
                    card,
                ) {
                    if control.is_cancelled() {
                        tracing::debug!(%error, "ignoring custom tool failure during cancellation");
                        continue;
                    }
                    settled = self.fail_turn(
                        session_id,
                        turn,
                        native_ref,
                        &format!("could not return the custom tool result: {error}"),
                    );
                    break;
                }
                continue;
            }
            let event = early_events
                .pop_front()
                .or_else(|| events.next_timeout(EVENT_POLL_INTERVAL));
            let event = match event {
                Some(ApiEvent::SoftInterruptInjected {
                    client_ids, point, ..
                }) => {
                    self.input_injected(session_id, &client_ids, &point);
                    continue;
                }
                Some(ApiEvent::PermissionRequest {
                    request_id,
                    tool_name,
                    description,
                    ..
                }) => {
                    self.request_permission(
                        session_id,
                        client,
                        &request_id,
                        &tool_name,
                        &description,
                    );
                    continue;
                }
                Some(ApiEvent::MessageAccepted { .. }) => {
                    if let Some(fallback) = &mut fallback {
                        fallback.accepted = true;
                    }
                    continue;
                }
                // jcode's own failover, not counted here.
                Some(ApiEvent::ConnectionPhase { phase, .. })
                    if phase.starts_with("retrying on") =>
                {
                    self.notice(native_ref, format!("jcode: {phase}"));
                    continue;
                }
                Some(event) => event,
                None if client.is_closed() => {
                    settled = self.fail_turn(
                        session_id,
                        turn,
                        native_ref,
                        "jcode event stream ended before a terminal turn event",
                    );
                    break;
                }
                None => continue,
            };
            let unsuccessful = matches!(
                &event,
                ApiEvent::TurnDone {
                    success: Some(false),
                    ..
                }
            );
            let Some(chunk) = accumulator.push(event) else {
                continue;
            };
            if let Some(fallback) = &mut fallback {
                let acted = matches!(
                    &chunk,
                    StreamChunk::Delta {
                        category: VisibilityCategory::UserOutput,
                        ..
                    } | StreamChunk::Tool(_)
                        | StreamChunk::ToolCall { .. }
                );
                fallback.acted |= acted;
                if acted || matches!(chunk, StreamChunk::Done(_)) {
                    self.report_held(native_ref, fallback);
                }
            }
            match chunk {
                StreamChunk::ToolCall {
                    session_id: tool_session,
                    call_id,
                    name,
                    input,
                } => calls.push_back((tool_session, call_id, name, input, Instant::now())),
                StreamChunk::Tool(tool) => self.emit_tool(native_ref, &tool),
                StreamChunk::Usage(usage) => self
                    .sink
                    .emit("stream", json!({"sessionRef": native_ref, "usage": usage})),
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
                    let ended = self.settle_inputs(session_id, control, client, events, false);
                    // The model did not wait for the answers. Another step may
                    // follow, which knows nothing of the questions.
                    self.cancel_questions_for_session(session_id, SessionStatus::Running);
                    let follows = control.follows(ended.running_again);
                    let step = if follows || of_daemon {
                        None
                    } else {
                        self.skill_step(session_id, control, client, native_ref, &text)
                    };
                    if let Some(fallback) = &mut fallback {
                        fallback.answered(step.as_deref());
                    }
                    // A late user input starts a distinct turn; a skill nudge is internal.
                    let output = if step.is_none()
                        && !unsuccessful
                        && control.output_generation.is_some()
                        && !control.is_cancelled()
                        && mode.can_publish()
                    {
                        accumulator.take_output()
                    } else {
                        None
                    };
                    if follows || of_daemon {
                        if let Some(output) = output {
                            let runs = lock(&self.runs);
                            if runs.get(session_id).is_some_and(|run| run.turn == turn) {
                                self.commit_output(
                                    session_id,
                                    native_ref,
                                    turn,
                                    control,
                                    Some(output),
                                );
                            }
                        }
                        if !follows {
                            settled = true;
                            break;
                        }
                    } else if step.is_none() {
                        // What was read while settling belongs to the next turn.
                        let mut rest = ended.events;
                        let retired =
                            self.retire_run(session_id, turn, SessionStatus::Idle, || {
                                self.commit_output(session_id, native_ref, turn, control, output);
                                self.end_skill_run(session_id);
                                if let Some(mut feed) = feed.take() {
                                    feed.backlog.append(&mut rest);
                                    self.attach_idle(
                                        session_id, control, client, native_ref, config, feed,
                                    );
                                }
                            });
                        match Self::retired(retired) {
                            Ok(done) => settled = done,
                            Err(error) => {
                                tracing::error!(%error, "could not persist the terminal Session status");
                                self.emit_stream_error(
                                    native_ref,
                                    format!(
                                        "could not persist the terminal Session status: {error}"
                                    ),
                                );
                                settled = true;
                            }
                        }
                        break;
                    }
                    mode = mode.following();
                    accumulator = TurnAccumulator::default();
                    early_events = ended.events;
                    emitted_user_output = false;
                    self.open_steering(session_id, control);
                }
                StreamChunk::Error(message) => {
                    let mut status = if control.is_cancelled() {
                        SessionStatus::Idle
                    } else {
                        SessionStatus::Error
                    };
                    let mut report = (status == SessionStatus::Error).then_some(message);
                    if fallback.is_none()
                        && let Some(message) = report.take()
                    {
                        self.emit_stream_error(native_ref, message);
                    }
                    let ended = self.settle_inputs(session_id, control, client, events, true);
                    // Nor may one stay open for the next step or in the way
                    // of the question `recover` asks.
                    self.cancel_questions_for_session(session_id, SessionStatus::Running);
                    let follows = control.follows(ended.running_again);
                    if !follows && let (Some(fallback), Some(message)) = (&mut fallback, &report) {
                        let recovery = self.recover(
                            session_id,
                            control,
                            client,
                            native_ref,
                            events,
                            &ended.events,
                            fallback,
                            message,
                        );
                        match recovery {
                            Ok(Recovery::Resumed) => {
                                accumulator = TurnAccumulator::default();
                                early_events = VecDeque::new();
                                emitted_user_output = false;
                                self.open_steering(session_id, control);
                                continue;
                            }
                            Ok(Recovery::Stopped(note)) => {
                                status = SessionStatus::Idle;
                                report = note;
                            }
                            Ok(Recovery::Failed(message)) => report = Some(message),
                            Err(error) => {
                                report = Some(format!("{message}\nfallback failed: {error:#}"));
                            }
                        }
                    }
                    if let Some(message) = report {
                        self.emit_stream_error(native_ref, message);
                    }
                    if follows {
                        mode = mode.following();
                        accumulator = TurnAccumulator::default();
                        early_events = ended.events;
                        emitted_user_output = false;
                        self.open_steering(session_id, control);
                        continue;
                    }
                    if of_daemon {
                        settled = true;
                        break;
                    }
                    match self.finish_turn(session_id, turn, status) {
                        Ok(done) => settled = done,
                        Err(error) => {
                            tracing::error!(%error, "could not persist the terminal Session status");
                            self.emit_stream_error(
                                native_ref,
                                format!("could not persist the terminal Session status: {error}"),
                            );
                            settled = true;
                        }
                    }
                    break;
                }
            }
        }

        if !settled
            && self.is_current_turn(session_id, turn)
            && !self.fail_turn(
                session_id,
                turn,
                native_ref,
                "jcode event stream ended before a terminal turn event",
            )
        {
            tracing::warn!(session_id, turn, "turn ended after it was retired");
        }
    }

    /// A plan approved during the turn seeds its SKILL.state run now that the
    /// Session is free; an errored turn drops the approval instead.
    fn after_pump(self: &Arc<Self>, session_id: &str, of_loop: bool) {
        let goal = lock(&self.plan_approvals).get(session_id).map(|approval| {
            format!(
                "{}\n\nChosen direction: {}\n\n{}",
                approval.title, approval.label, approval.html
            )
        });
        let Some(goal) = goal else {
            return;
        };
        let idle = self
            .sessions
            .get(session_id)
            .is_some_and(|s| s.status == SessionStatus::Idle);
        if idle && let Err(error) = self.start_skill_run(session_id, &goal, of_loop) {
            tracing::error!(%error, "could not start the approved plan's skill run");
            self.emit_stream_error(
                &self.session_ref(session_id),
                format!("could not start the approved plan: {error:#}"),
            );
        }
        // Kept until now: it holds waiting inputs back for the run's turn.
        lock(&self.plan_approvals).remove(session_id);
    }

    fn output_generation(&self, session_id: &str) -> Option<u64> {
        let selection = lock(&self.output_selection);
        (selection.1.as_deref() == Some(session_id)).then_some(selection.0)
    }

    fn commit_output(
        &self,
        session_id: &str,
        native_ref: &str,
        turn: u64,
        control: &RunControl,
        text: Option<String>,
    ) {
        if let (Some(generation), Some(text)) = (control.output_generation, text)
            && !control.is_cancelled()
            && self.output_generation(session_id) == Some(generation)
        {
            let part = control.output_part.fetch_add(1, Ordering::Relaxed);
            let mut payload = json!({
                "sessionRef": native_ref,
                "generation": generation,
                "turn": turn,
                "part": part,
            });
            payload["text"] = Value::String(text);
            self.sink.emit("output.commit", payload);
        }
    }

    fn emit_tool(&self, session_ref: &str, tool: &ToolBlock) {
        self.sink
            .emit("stream", json!({"sessionRef": session_ref, "tool": tool}));
    }

    fn emit_stream_error(&self, session_ref: &str, message: impl Into<String>) {
        self.sink.emit(
            "stream",
            json!({
                "sessionRef": session_ref,
                "error": true,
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
    /// End `turn` and set the Session's status in one step, so that no other
    /// turn can start in between and have its status overwritten. An
    /// interrupted or failed turn also gives every undelivered input back.
    fn retire_run(
        &self,
        session_id: &str,
        turn: u64,
        status: SessionStatus,
        report: impl FnOnce(),
    ) -> Option<(ActiveRun, Result<()>)> {
        let mut runs = lock(&self.runs);
        if runs.get(session_id).is_none_or(|run| run.turn != turn) {
            return None;
        }
        let run = runs.remove(session_id)?;
        self.withdraw_questions(session_id);
        report();
        if status == SessionStatus::Error || run.control.is_cancelled() {
            self.return_inputs(session_id, InputQueue::take_all);
        }
        let status = self.set_status(session_id, status);
        drop(runs);
        record_turn_metrics(run.started_at);
        Some((run, status))
    }

    fn fail_turn(&self, session_id: &str, turn: u64, session_ref: &str, message: &str) -> bool {
        let control = lock(&self.runs)
            .get(session_id)
            .filter(|run| run.turn == turn)
            .map(|run| Arc::clone(&run.control));
        let Some(control) = control else {
            return false;
        };
        let taken = self.close_steering(session_id, &control);
        self.inputs_taken(session_id, &taken);
        control.cancel();
        let retired = self.retire_run(session_id, turn, SessionStatus::Error, || {
            self.emit_stream_error(session_ref, message);
        });
        let Some((_, status)) = retired else {
            return false;
        };
        control.complete();
        if let Err(error) = status {
            self.emit_stream_error(
                session_ref,
                format!("{message}; could not persist the terminal Session status: {error}"),
            );
        }
        true
    }

    /// A turn that ends while its skill run is still Active was interrupted or
    /// failed mid-loop: the driver only ends a turn for done or blocked runs,
    /// which already carry their terminal phase.
    fn end_skill_run(&self, session_id: &str) {
        if let Some(run) = lock(&self.skill_runs).get(session_id).cloned()
            && *lock(&run.phase) == RunPhase::Active
        {
            *lock(&run.phase) = RunPhase::Blocked;
            self.emit_skill_state(session_id, &run);
        }
    }

    fn finish_turn(&self, session_id: &str, turn: u64, status: SessionStatus) -> Result<bool> {
        let retired = self.retire_run(session_id, turn, status, || {
            self.end_skill_run(session_id);
        });
        Self::retired(retired)
    }

    fn retired(retired: Option<(ActiveRun, Result<()>)>) -> Result<bool> {
        let Some((active, status)) = retired else {
            return Ok(false);
        };
        active.control.complete();
        status?;
        Ok(true)
    }
}

/// `PlanGoal` planning phase: read-only goal-setting on the plan model.
/// Rewrites the prompt with the preamble and overrides the turn's model.
fn apply_plangoal_transform(cfg: &Config, session: &mut Session, text: &mut String) {
    if let Some(plan) = cfg.models.plan.clone().or(cfg.models.default.clone()) {
        session.model = Some(plan.model);
        session.model_effort = plan.effort;
    }
    let grilling = if cfg.modes.grilling.unwrap_or(false) {
        " Interrogate the user with eht_question until the goal, scope, constraints, and acceptance criteria are unambiguous before presenting any plan."
    } else {
        ""
    };
    let languages: Vec<&str> = [
        cfg.modes.quint.unwrap_or(false).then_some("Quint"),
        cfg.modes.alloy.unwrap_or(false).then_some("Alloy"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let spec = if languages.is_empty() {
        String::new()
    } else {
        format!(
            " Before presenting the plan, write a {} specification of the plan's core state machine or invariants and submit it with eht_spec; iterate on the user's feedback until they approve, then present the plan.",
            languages.join(" or ")
        )
    };
    *text = format!(
        "{PLANGOAL_PREAMBLE} Pin down the goal and approach with the user; do not write code or modify files. When the goal and plan are concrete, present them with eht_plan — the user decides.{grilling}{spec}{USER_INPUT_MARKER}{text}"
    );
}

/// Self-contained HTML document for grid blocks, placed on a CSS grid in
/// block order. HTML blocks embed as-is; text renders escaped, images as
/// `<img>` with their reference as `src`.
fn card_document(blocks: &[GridBlock]) -> String {
    let mut body = String::new();
    for block in blocks {
        let content = match block.content_type {
            crate::types::ContentType::Html => block.content.clone(),
            crate::types::ContentType::Image => format!(
                "<img src='{}' style='max-width:100%'>",
                block.content.replace('\'', "&#39;")
            ),
            crate::types::ContentType::Markdown | crate::types::ContentType::Text => format!(
                "<pre style='white-space:pre-wrap'>{}</pre>",
                block
                    .content
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            ),
        };
        let _ = std::fmt::Write::write_fmt(
            &mut body,
            format_args!(
                "<div style='grid-row:{} / span {};grid-column:{} / span {}'>{}</div>",
                block.row + 1,
                block.row_span,
                block.col + 1,
                block.col_span,
                content
            ),
        );
    }
    format!(
        "<!doctype html><meta charset=utf-8><body style='background:#1a1b26;color:#c0caf5;margin:0'>         <div style='display:grid;grid-template-columns:repeat(12,1fr);gap:8px;padding:8px'>{body}</div>"
    )
}

/// Plan card as a self-contained HTML document.
fn plan_document(title: &str, html: &str) -> String {
    format!(
        "<!doctype html><meta charset=utf-8><title>{}</title>         <body style='font-family:sans-serif;background:#1a1b26;color:#c0caf5;max-width:60em;margin:2em auto'>{html}",
        title.replace('&', "&amp;").replace('<', "&lt;")
    )
}

/// `tool.question` payload; `options` is omitted when absent.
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
}

/// The UI shares one app across action threads and the SDK event worker
/// threads, so this must hold.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EhtApp>();
};

impl EhtApp {
    /// Connects to the user's shared jcode SDK runtime. Startup requires the
    /// API bridge to advertise the `session_tools` capability.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared runtime cannot connect or its API
    /// bridge lacks `session_tools`.
    pub fn new(sink: Arc<dyn EventSink>) -> Result<Self> {
        let config_dir = config::user_config_dir();
        let visibility = config::load(config_dir.as_deref(), None)?.visibility();
        let connect: JcodeConnector = Arc::new(jcode::connect_shared_runtime);
        let client = connect()?;
        require_session_tools(&client)?;
        drop(client);
        let state_root = crate::dirs::state_root()
            .ok_or_else(|| anyhow!("no state directory: set HOME or XDG_STATE_HOME"))?;
        let mut inner = Inner::new(sink, connect, config_dir, state_root);
        inner.claude_skills = home::home_dir().map(|home| home.join(".claude/skills"));
        inner.jcode_home = crate::import::jcode_home();
        *lock(&inner.visibility) = visibility;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Snapshots of every workflow run for the `/workflows` TUI view.
    #[must_use]
    pub fn workflow_views(&self) -> Vec<crate::workflow::WorkflowRunView> {
        self.inner.workflow_views()
    }

    /// Pause/resume/resume-run for the `/workflows` panel; see Inner.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs or unsupported states.
    pub fn workflow_toggle_pause(&self, run_id: &str) -> Result<&'static str, String> {
        self.inner.workflow_toggle_pause(run_id)
    }

    /// Stop a whole workflow run.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs.
    pub fn workflow_stop_run(&self, run_id: &str) -> Result<(), String> {
        self.inner.workflow_stop_run(run_id)
    }

    /// Stop one workflow agent without retries.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs or agents.
    pub fn workflow_stop_agent(&self, run_id: &str, seq: usize) -> Result<(), String> {
        self.inner.workflow_stop_agent(run_id, seq)
    }

    /// Restart one workflow agent without consuming its retry budget.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs or agents.
    pub fn workflow_restart_agent(&self, run_id: &str, seq: usize) -> Result<(), String> {
        self.inner.workflow_restart_agent(run_id, seq)
    }

    /// Save the run's script as a workspace workflow file.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown runs, invalid names, or write failures.
    pub fn workflow_save(&self, run_id: &str) -> Result<std::path::PathBuf, String> {
        self.inner.workflow_save(run_id)
    }

    /// Provider picker rows: `auto` first, then the Providers jcode reports as
    /// authenticated, then the rest. Capability flags describe the SDK-backed
    /// features and preserved UI contract (ADR-0015).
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

        provider_views(&statuses)
    }

    /// Opens a Workspace folder and rehydrates its Session index (ADR-0001),
    /// returning the resolved absolute path.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or non-absolute path, or an unreadable or
    /// corrupt existing session index.
    #[tracing::instrument(level = "info", skip(self), err(Display))]
    pub fn open_workspace(&self, path: &str) -> Result<String> {
        let path = require_arg("openWorkspace", path)?;
        // Refused folders are not switched to.
        self.inner.require_trust(std::path::Path::new(path))?;
        let workspace = self.inner.workspaces.open(path)?;
        // After the trust check, and before the index is loaded.
        let env = crate::import::Env {
            jcode_home: self.inner.jcode_home.as_deref(),
            uid: crate::import::current_uid(),
        };
        if let Some(line) = crate::import::run(&self.inner.sessions, &workspace, &env) {
            *lock(&self.inner.import_line) = Some(line);
        }
        *lock(&self.inner.current) = None;
        self.inner.detach_except(None);
        self.inner.sessions.load(&workspace)?;
        self.inner.emit_sessions();
        tracing::info!(
            sessions = self.inner.sessions.list().len(),
            "workspace opened"
        );
        Ok(workspace.path.to_string_lossy().into_owned())
    }

    /// The line about the import of an earlier version's sessions (ADR-0033)
    /// that opening a Workspace left to be shown, once.
    #[must_use]
    pub fn take_import_line(&self) -> Option<String> {
        lock(&self.inner.import_line).take()
    }

    /// Sidebar Session list.
    #[must_use]
    pub fn list_sessions(&self) -> Vec<SessionView> {
        self.inner.session_views(self.inner.sessions.list())
    }

    /// Creates a persistent SDK Session in the shared jcode runtime. EHT keeps
    /// the returned native session id so it remains attachable after restart.
    ///
    /// Provider authentication is checked by the retained `auth status` CLI
    /// probe. The SDK currently has no request field that binds a session to
    /// the selected Provider; EHT reports a route mismatch before sending.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid arguments, an unavailable Provider, an
    /// unsupported session-tools capability, SDK session creation failure, or
    /// an unwritable EHT session index.
    #[tracing::instrument(level = "info", skip(self), err(Display))]
    pub fn create_session(&self, provider: &str, workspace_path: &str) -> Result<SessionView> {
        let provider = require_arg("createSession provider", provider)?;
        let workspace_path = require_arg("createSession workspacePath", workspace_path)?;

        let known = self.list_providers();
        let Some(view) = known.iter().find(|p| p.id == provider) else {
            bail!("createSession: unknown provider \"{provider}\"");
        };
        if !view.available {
            // The footer clips long notices, so the command to run comes first.
            if view.login_command.is_empty() {
                bail!(
                    "createSession: provider \"{provider}\" is not authenticated ({})",
                    view.status
                );
            }
            bail!(
                "Run `{}`: provider \"{provider}\" is not authenticated ({})",
                view.login_command,
                view.status
            );
        }

        self.create_native_session(provider, workspace_path)
    }

    /// [`EhtApp::create_session`] once the Provider is known to be usable.
    fn create_native_session(&self, provider: &str, workspace_path: &str) -> Result<SessionView> {
        let workspace = self.inner.workspaces.open(workspace_path)?;
        let models = self.inner.load_config(&workspace.path)?.models;
        let client = (self.inner.connect)()?;
        require_session_tools(&client)?;
        let native_session =
            client.create_session(Some(workspace.path.to_string_lossy().into_owned()))?;
        let mut session =
            self.inner
                .sessions
                .create(provider, &workspace, &native_session.session_id)?;
        if let Some(spec) = models.default {
            session = self.inner.sessions.set_model_spec(&session.id, spec)?;
        }
        *lock(&self.inner.current) = Some(session.id.clone());
        self.inner.detach_except(Some(&session.id));
        // Kept from here on: the first prompt can be minutes away.
        lock(&self.inner.unsent).insert(session.id.clone(), client);
        self.inner.emit_sessions();
        SESSIONS_CREATED.add(1, &[KeyValue::new("provider", provider.to_string())]);
        tracing::info!(session_id = %session.id, native_ref = %session.native_ref, "SDK session created");
        Ok(self.inner.session_views(vec![session]).remove(0))
    }

    /// Attaches to the native SDK session before exposing it as resumed, and
    /// restores its transcript. Existing CLI-created native refs are passed
    /// through unchanged; incompatible refs surface the SDK attach error rather
    /// than being silently replaced.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown Session id, or when the native
    /// session cannot be attached to the shared runtime.
    pub fn resume_session(&self, session_id: &str) -> Result<()> {
        let session_id = require_arg("resumeSession", session_id)?;
        let session = self.require_session(session_id)?;
        *lock(&self.inner.current) = Some(session.id.clone());
        self.inner.detach_except(Some(&session.id));
        lock(&self.inner.restoring).insert(session.id.clone());
        let resumed = self.inner.restore_session(&session);
        lock(&self.inner.restoring).remove(&session.id);
        if session.effort_sent && resumed.is_ok() {
            self.inner.learn_provider(&session.id);
        }
        // The transcript stays readable; the next turn is refused until then.
        if let Err(error) = self.inner.load_config(&session.workspace.path) {
            let native_ref = self.inner.session_ref(&session.id);
            self.inner
                .emit_stream_error(&native_ref, format!("{error:#}"));
        }
        self.inner.emit_sessions();
        // Entered while the transcript was on its way.
        let delivered = self.inner.deliver_inputs(&session.id);
        resumed.and(delivered)
    }

    /// Starts one SDK turn on a worker thread and returns immediately; output
    /// arrives as `stream` and `sessions` events.
    ///
    /// # Errors
    ///
    /// Returns an error for blank arguments, an unknown Session, a duplicate
    /// live turn, or a persisted Fast-mode preference that the SDK cannot apply.
    /// Activate a SKILL.state run on a Session with the built-in coding spec
    /// and drive the first step. `goal` becomes both the initial state goal
    /// and the first observation. Activation fails when a run exists already.
    ///
    /// # Errors
    ///
    /// Returns an error when the Session is unknown, a run exists already, or
    /// the first step cannot be sent.
    pub fn start_skill_run(&self, session_id: &str, goal: &str) -> Result<()> {
        self.inner.start_skill_run(session_id, goal, false)
    }

    /// Resume a run whose files survive an app restart.
    ///
    /// # Errors
    ///
    /// Returns an error when the Session is unknown, already running, has no
    /// valid skill files, or the first step cannot be sent.
    pub fn resume_skill_run(&self, session_id: &str) -> Result<()> {
        self.inner.resume_skill_run(session_id)
    }

    /// Send a user prompt; rejected while a SKILL.state loop owns the Session.
    ///
    /// # Errors
    ///
    /// Returns an error for blank arguments, an unknown Session, a duplicate
    /// live turn, an active skill run, or a persisted Fast-mode preference
    /// that the SDK cannot apply.
    pub fn send_prompt(&self, session_id: &str, text: &str) -> Result<()> {
        self.inner.ensure_no_skill_run(session_id)?;
        self.inner.send_prompt_inner(session_id, text)
    }

    /// Accept one input; `id` names it in the `input.*` events. Returns at once
    /// and fixes the input's place in the order. Follow with
    /// [`Self::deliver_inputs`] on a worker thread.
    pub fn accept_input(&self, session_id: &str, id: String, text: String) {
        let expected = lock(&self.inner.expected).take_if(|(expected, _)| *expected == id);
        let origin = expected.map_or(Origin::Typed, |(_, origin)| origin);
        self.inner
            .with_inputs(session_id, |queue| queue.accept_from(id, text, origin));
    }

    /// Say that the input `id`, not accepted yet, is a repetition of `/loop`:
    /// its turn gets a turn of its own and fewer tools.
    pub fn expect_repetition(&self, id: &str) {
        *lock(&self.inner.expected) = Some((id.to_string(), Origin::Loop));
    }

    /// Bring accepted inputs to the model: into the running turn, or as a new
    /// one. `input.delivered` and `input.returned` report what became of them.
    ///
    /// # Errors
    ///
    /// Returns an error when a turn is needed and cannot start; the inputs are
    /// returned then.
    #[tracing::instrument(level = "debug", skip(self), err(level = "warn", Display))]
    pub fn deliver_inputs(&self, session_id: &str) -> Result<()> {
        self.inner.deliver_inputs(session_id)
    }

    /// Requests cancellation through the SDK and waits for the daemon to
    /// release the session before making it available for another turn.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown Session id, or if the jcode
    /// runtime does not stop the turn before the cancellation deadline.
    #[tracing::instrument(level = "info", skip(self), err(Display))]
    pub fn interrupt(&self, session_id: &str) -> Result<()> {
        let session_id = require_arg("interrupt", session_id)?;
        let session = self.require_session(session_id)?;
        // Held until the waiting inputs are back, so that a turn on its way to
        // start cannot claim them in between.
        let runs = lock(&self.inner.runs);
        let control = runs.get(&session.id).map(|run| Arc::clone(&run.control));
        if control.is_none() {
            self.inner
                .return_inputs(&session.id, InputQueue::take_waiting);
        }
        drop(runs);
        let Some(control) = control else {
            self.inner
                .cancel_questions_for_session(&session.id, SessionStatus::Idle);
            return Ok(());
        };

        // The daemon keeps queued inputs across a cancellation, so take them
        // back first. Marking comes before that: nothing may join any more.
        control.mark_cancelled();
        self.inner.close_steering(&session.id, &control);
        control.cancel();
        let cancelled_questions = self
            .inner
            .cancel_questions_for_session(&session.id, SessionStatus::Running);
        tracing::info!(cancelled_questions, "interrupting SDK session turn");
        if !control.wait_for_completion(CANCEL_SETTLE_TIMEOUT + Duration::from_secs(1)) {
            bail!("timed out waiting for jcode to release the Session after cancellation");
        }
        if self
            .inner
            .sessions
            .get(&session.id)
            .is_some_and(|session| session.status == SessionStatus::Error)
        {
            bail!("jcode did not stop the Session cleanly; it is marked Error");
        }
        Ok(())
    }

    /// ADR-0004: Plan Mode configures the next turn's SDK tool allowlist; a
    /// running turn is unaffected.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown Session id.
    #[tracing::instrument(level = "debug", skip(self), err(Display))]
    pub fn set_plan_mode(&self, session_id: &str, active: bool) -> Result<PlanModeResult> {
        let session_id = require_arg("setPlanMode sessionId", session_id)?;
        let session = self.require_session(session_id)?;
        lock(&self.inner.plan_modes).insert(session.id.clone(), active);
        // The daemon still has the tools of the other setting.
        self.inner.detach(&session.id);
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

    /// The models of the logged-in Providers, then those of jcode's provider
    /// profiles, the Session's own one marked; and why the profiles could not
    /// be read, if so. Blocks on the auth probe and the runtime.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown Session, when jcode cannot be asked, or
    /// when it offers no model.
    pub fn list_models(&self, session_id: &str) -> Result<(Vec<Choice>, Option<&'static str>)> {
        self.models_for(
            session_id,
            &jcode::auth_status()?,
            models::jcode_config().as_deref(),
        )
    }

    fn models_for(
        &self,
        session_id: &str,
        logins: &[jcode::ProviderStatus],
        jcode_config: Option<&std::path::Path>,
    ) -> Result<(Vec<Choice>, Option<&'static str>)> {
        let session = self.require_session(session_id)?;
        // A running turn's connection is attached already.
        let running = lock(&self.inner.runs)
            .get(&session.id)
            .and_then(|run| run.control.connection());
        let (client, native_ref) = if let Some(connection) = running {
            connection
        } else {
            let (client, attached) = self.inner.attach_native(&session.id)?;
            (client, attached.native_ref)
        };
        let runtime = client.get_runtime_info(&native_ref)?;
        let mut models = models::choices(
            &runtime.routes,
            logins,
            session.model.as_deref(),
            runtime.model.as_deref(),
            runtime.auth_method.as_deref(),
        );
        let problem = jcode_config.and_then(|path| {
            models::add_profile_models(&mut models, session.model.as_deref(), path)
        });
        if models.is_empty() {
            let why = problem.map(|why| format!("; {why}")).unwrap_or_default();
            bail!("jcode offers no model of a logged-in Provider{why}");
        }
        Ok((models, problem))
    }

    /// Selects the model for the next turn through the SDK's session API.
    ///
    /// # Errors
    ///
    /// Returns an error for blank arguments, an unknown Session id or a suffix
    /// that is not a reasoning effort.
    #[tracing::instrument(level = "debug", skip(self), err(Display))]
    pub fn set_model(&self, session_id: &str, model: &str) -> Result<()> {
        let session_id = require_arg("setModel sessionId", session_id)?;
        let model = require_arg("setModel model", model)?;
        let spec = match ModelSpec::parse(model) {
            Ok(spec) => spec,
            // What the model list wrote names a route, whatever its colons.
            Err(_) if self.offers(session_id, model) => ModelSpec {
                model: model.to_string(),
                effort: None,
            },
            Err(error) => bail!("{error}"),
        };
        // Another model may come from another Provider.
        if self.require_session(session_id)?.model.as_deref() != Some(spec.model.as_str()) {
            lock(&self.inner.runtime_providers).remove(session_id);
        }
        self.inner.sessions.set_model_spec(session_id, spec)?;
        self.inner.emit_sessions();
        Ok(())
    }

    /// Whether the runtime lists a route that `/model` names `value`.
    fn offers(&self, session_id: &str, value: &str) -> bool {
        self.inner
            .attach_native(session_id)
            .and_then(|(client, session)| Ok(client.get_runtime_info(&session.native_ref)?))
            .is_ok_and(|runtime| models::offers(&runtime.routes, value))
    }

    /// Sets supported session preferences for the next SDK turn.
    ///
    /// The SDK does not expose per-turn `OpenAI` service-tier configuration, so
    /// Fast mode is rejected rather than silently ignored.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown Session id, unsupported Fast
    /// mode, or a failed index write.
    #[tracing::instrument(level = "debug", skip(self), err(Display))]
    pub fn set_run_options(
        &self,
        session_id: &str,
        fast_mode: bool,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<SessionView> {
        let session_id = require_arg("setRunOptions sessionId", session_id)?;
        if fast_mode {
            bail!(
                "Fast mode requires a per-turn service-tier API, which the jcode SDK does not expose"
            );
        }
        let current = self.require_session(session_id)?;
        // Back to the default with an override in place and nothing to
        // replace it with: only where clearing it is known to work.
        if reasoning_effort.is_none()
            && current.effort_sent
            && self
                .inner
                .config_for(session_id, &current.workspace.path)?
                .models
                .reasoning_effort
                .is_none()
            && current.model_effort.is_none()
            && !self.inner.clears_effort(&current)
        {
            bail!(
                "the jcode SDK cannot clear a previously set reasoning-effort override; choose the explicit `none` effort instead"
            );
        }
        let session =
            self.inner
                .sessions
                .set_run_options(session_id, fast_mode, reasoning_effort)?;
        self.inner.emit_sessions();
        Ok(self.inner.session_views(vec![session]).remove(0))
    }

    /// Stores an answer for the currently waiting callback, or buffers it
    /// until the model makes its next continuation call.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank or unknown request id, or if the question
    /// has already been answered or was rejected by [`EhtApp::shutdown`].
    /// Set the Session's mode (`interactive` or `plangoal`).
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown Session or mode name.
    pub fn set_mode(&self, session_id: &str, mode: &str) -> Result<()> {
        self.require_session(session_id)?;
        let parsed: DefaultMode = serde_json::from_value(json!(mode))
            .map_err(|_| anyhow!("Unknown mode: {mode} (interactive|plangoal)"))?;
        lock(&self.inner.modes).insert(session_id.to_string(), parsed);
        self.inner.detach(session_id);
        self.inner.emit_sessions();
        Ok(())
    }

    /// Switch the Session to the other mode and name it.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown Session, or when its mode comes from a
    /// config file that cannot be read.
    pub fn cycle_mode(&self, session_id: &str) -> Result<&'static str> {
        let _one = lock(&self.inner.switching);
        self.require_session(session_id)?;
        let next = match self.inner.mode_of(session_id)? {
            DefaultMode::Interactive => DefaultMode::PlanGoal,
            DefaultMode::PlanGoal => DefaultMode::Interactive,
        }
        .as_str();
        self.set_mode(session_id, next)?;
        Ok(next)
    }

    /// Step the effort: default, low, medium, high, default. A level outside
    /// that ring goes to the default. Returns the new choice.
    ///
    /// # Errors
    ///
    /// As [`EhtApp::set_run_options`].
    pub fn cycle_effort(&self, session_id: &str) -> Result<Option<ReasoningEffort>> {
        let _one = lock(&self.inner.switching);
        let next = match self.require_session(session_id)?.reasoning_effort {
            None => Some(ReasoningEffort::Low),
            Some(ReasoningEffort::Low) => Some(ReasoningEffort::Medium),
            Some(ReasoningEffort::Medium) => Some(ReasoningEffort::High),
            Some(_) => None,
        };
        self.set_run_options(session_id, false, next)?;
        Ok(next)
    }

    /// The effective mode of one Session.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown Session, or when its mode comes from a
    /// config file that cannot be read.
    pub fn mode_of(&self, session_id: &str) -> Result<String> {
        self.require_session(session_id)?;
        Ok(self.inner.mode_of(session_id)?.as_str().to_string())
    }

    /// # Errors
    ///
    /// Returns an error for a blank or unknown request id, or when the
    /// question was already answered or rejected.
    pub fn answer_question(&self, request_id: &str, answer: &str) -> Result<()> {
        let request_id = require_arg("answerQuestion requestId", request_id)?;
        self.inner
            .answer_question(request_id, answer)
            .map_err(|message| anyhow!(message))
    }

    /// Stops every live SDK turn and rejects pending questions. Returns once
    /// the daemon has been asked to stop, or after [`QUIT_CANCEL_TIMEOUT`].
    pub fn shutdown(&self) {
        self.stop_monitors("eht quit");
        let deadline = Instant::now() + QUIT_CANCEL_TIMEOUT;
        let pending: Vec<PendingQuestion> = lock(&self.inner.pending)
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        for question in pending {
            question
                .answer
                .complete(Err("app shutting down".to_string()));
        }
        let runs: Vec<_> = {
            let mut runs = lock(&self.inner.runs);
            self.inner.closing.store(true, Ordering::Relaxed);
            runs.drain().collect()
        };
        self.inner.detach_except(None);
        for (_, run) in &runs {
            run.control.mark_cancelled();
        }
        self.inner.take_back_inputs(&runs);
        for (_, run) in &runs {
            run.control.cancel();
            record_turn_metrics(run.started_at);
        }
        while runs.iter().any(|(_, run)| run.control.owes_cancel()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        // The next `eht` must not find these Sessions still running.
        for (session_id, _) in &runs {
            if let Err(error) = self.inner.set_status(session_id, SessionStatus::Idle) {
                tracing::warn!(%error, session_id, "could not persist the Session status");
            }
        }
    }

    /// The budgets a `/loop` of this Session gets (ADR-0031).
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown Session or a config that cannot be used.
    pub fn loop_budgets(&self, session_id: &str) -> Result<crate::loop_run::Budgets> {
        let session = self.require_session(session_id)?;
        let config = self.inner.config_for(session_id, &session.workspace.path)?;
        Ok((&config.loops).into())
    }

    /// `/mcp`: the configured MCP servers of `workspace`, with what the runtime
    /// says about them when a Session is given.
    ///
    /// # Errors
    ///
    /// Returns an error when the folder is not trusted or `jcode mcp list`
    /// cannot be read. A runtime that cannot be asked is a note instead.
    pub fn mcp_overview(
        &self,
        env: &mcp::Environment,
        workspace: &std::path::Path,
        session_id: Option<&str>,
    ) -> Result<mcp::Overview> {
        self.inner.require_trust(workspace)?;
        let mut overview = mcp::list(env, workspace)?;
        if let Some(session_id) = session_id {
            let runtime = self
                .mcp_runtime(session_id)
                .unwrap_or_else(|error| mcp::Runtime {
                    problem: Some(format!("{error:#}")),
                    ..mcp::Runtime::default()
                });
            mcp::apply_runtime(env, &mut overview, &runtime);
        }
        Ok(overview)
    }

    /// What jcode says about the MCP servers of the Session. A new attachment
    /// makes it report which ones failed; a running turn keeps its own
    /// connection, which only lists the tools.
    fn mcp_runtime(&self, session_id: &str) -> Result<mcp::Runtime> {
        let session = self.require_session(session_id)?;
        let running = lock(&self.inner.runs)
            .get(&session.id)
            .and_then(|run| run.control.connection());
        if let Some((client, native_ref)) = running {
            let tools = client.list_tools(&native_ref)?;
            return Ok(mcp::Runtime {
                tools: tools.into_iter().map(|tool| tool.name).collect(),
                ..mcp::Runtime::default()
            });
        }
        // An empty session can be gone from the runtime; this replaces it.
        let session = if session.unsent == Some(false) {
            session
        } else {
            self.inner.attach_native(&session.id)?.1
        };
        let mut attached = None;
        after_release(|| {
            let client = (self.inner.connect)()?;
            // Subscribed first: the event can follow the reply at once.
            let events = client.events(None);
            client.attach_session(&session.native_ref)?;
            attached = Some((client, events));
            Ok(())
        })?;
        let (client, events) = attached.ok_or_else(|| anyhow!("attached without a connection"))?;
        let failed = client
            .supports("mcp_ready")
            .then(|| await_mcp_ready(&events, &session.native_ref))
            .flatten();
        let tools = held::list_tools(&client, &session.native_ref)?;
        Ok(mcp::Runtime {
            failed,
            tools: tools.into_iter().map(|tool| tool.name).collect(),
            problem: None,
        })
    }

    /// `/mcp test`: starts the server, so only in a trusted folder.
    ///
    /// # Errors
    ///
    /// Returns an error when the folder is not trusted.
    pub fn mcp_test(
        &self,
        env: &mcp::Environment,
        workspace: &std::path::Path,
        name: &str,
    ) -> Result<String> {
        self.inner.require_trust(workspace)?;
        Ok(mcp::test(env, workspace, name))
    }

    /// `/mcp logout`.
    ///
    /// # Errors
    ///
    /// Returns an error when the folder is not trusted.
    pub fn mcp_logout(
        &self,
        env: &mcp::Environment,
        workspace: &std::path::Path,
        name: &str,
    ) -> Result<String> {
        self.inner.require_trust(workspace)?;
        Ok(mcp::logout(env, workspace, name))
    }

    /// `/mcp login`, for the caller to run on the terminal.
    ///
    /// # Errors
    ///
    /// Returns an error when the folder is not trusted.
    pub fn mcp_login_command(
        &self,
        env: &mcp::Environment,
        workspace: &std::path::Path,
        name: &str,
    ) -> Result<std::process::Command> {
        self.inner.require_trust(workspace)?;
        mcp::login_command(env, workspace, name)
    }

    /// `/mcp add` (ADR-0032). Only what the user typed reaches this; the model
    /// has no tool for it.
    ///
    /// # Errors
    ///
    /// Returns an error when the folder is not trusted or nothing was written.
    pub fn mcp_add(
        &self,
        env: &mcp::Environment,
        workspace: &std::path::Path,
        server: &mcp::write::NewServer,
    ) -> Result<String> {
        self.inner.require_trust(workspace)?;
        let written = mcp::write::add(env, workspace, server)?;
        Ok(self.mcp_written(written, workspace))
    }

    /// `/mcp remove`, `enable` and `disable` (ADR-0032).
    ///
    /// # Errors
    ///
    /// Returns an error when the folder is not trusted or nothing was written.
    pub fn mcp_change(
        &self,
        env: &mcp::Environment,
        workspace: &std::path::Path,
        name: &str,
        scope: mcp::Scope,
        change: mcp::write::Change,
    ) -> Result<String> {
        self.inner.require_trust(workspace)?;
        let written = mcp::write::change(env, workspace, name, scope, change)?;
        Ok(self.mcp_written(written, workspace))
    }

    /// Say when a change applies. A project change alters what the folder's
    /// approval covers, and EHT leaves the record alone (ADR-0029): then no
    /// Session or turn starts until EHT was run again, `/new` included.
    fn mcp_written(&self, written: mcp::write::Written, workspace: &std::path::Path) -> String {
        let mcp::write::Written { message, changed } = written;
        if !changed {
            return message;
        }
        if self.inner.require_trust(workspace).is_ok() {
            return format!("{message}\nChanges apply from the next /new.");
        }
        let path = crate::trust::printable(&workspace.to_string_lossy());
        format!(
            "{message}\nQuit eht and run `eht {path}` to review and use the change: this \
             session takes no further turns."
        )
    }

    /// Where the tokens of a loop's child sessions are counted.
    #[must_use]
    pub fn loop_ledger(&self) -> Arc<crate::loop_run::Ledger> {
        Arc::clone(&self.inner.loop_ledger)
    }

    /// Whether nothing is under way in the Session: no turn (also one that
    /// waits for an answer), approved plan, skill run, restore or waiting
    /// input. `/loop` sends only then.
    #[must_use]
    pub fn is_idle(&self, session_id: &str) -> bool {
        let inner = &self.inner;
        // One lock at a time.
        let turn = lock(&inner.runs).contains_key(session_id);
        let plan = lock(&inner.plan_approvals).contains_key(session_id);
        let restoring = lock(&inner.restoring).contains(session_id);
        let skill_run = inner.ensure_no_skill_run(session_id).is_err();
        let waiting = inner.with_inputs(session_id, |queue| queue.is_waiting());
        !(turn || plan || restoring || skill_run || waiting)
    }

    pub(crate) fn select_output(&self, generation: u64, session_id: Option<&str>) {
        *lock(&self.inner.output_selection) = (generation, session_id.map(str::to_owned));
    }

    pub(crate) fn output_question_pending(&self, request_id: Option<&str>) -> bool {
        let pending = lock(&self.inner.pending);
        let unanswered = |question: &PendingQuestion| !question.answer.is_answered();
        if let Some(id) = request_id {
            pending.get(id).is_some_and(unanswered)
        } else {
            pending.values().any(unanswered)
        }
    }

    /// Current Visibility Mode per output category (CONTEXT.md).
    #[must_use]
    pub fn visibility(&self) -> VisibilitySettings {
        *lock(&self.inner.visibility)
    }

    /// Overwrites the Visibility Mode of one category.
    pub fn set_visibility(&self, category: VisibilityCategory, mode: VisibilityMode) {
        lock(&self.inner.visibility).set_mode(category, mode);
    }

    fn require_session(&self, session_id: &str) -> Result<Session> {
        self.inner
            .sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("Unknown session: {session_id}"))
    }
}

impl Inner {
    fn state_dir(&self, workspace: &std::path::Path) -> PathBuf {
        crate::dirs::workspace_state_dir(&self.state_root, workspace)
    }

    fn new(
        sink: Arc<dyn EventSink>,
        connect: JcodeConnector,
        config_dir: Option<PathBuf>,
        state_root: PathBuf,
    ) -> Self {
        let screen = Arc::clone(&sink);
        let monitors = Arc::new(crate::monitor::Monitors::new(move |ended| {
            screen.emit(
                "tool.monitor",
                json!({"sessionRef": ended.session_ref, "text": ended.text}),
            );
        }));
        Self {
            sink,
            monitors,
            connect,
            unsent: Mutex::new(HashMap::new()),
            recent: Arc::default(),
            config_dir,
            sessions: SessionStore::new(state_root.clone()),
            state_root,
            workspaces: WorkspaceStore::new(),
            browser_once: std::sync::OnceLock::new(),
            workflow_approved: Mutex::new(HashSet::new()),
            workflows: std::sync::Arc::new(Mutex::new(std::collections::HashMap::new())),
            subagent_slots: crate::subagent::SubagentSlots::new(2),
            loop_ledger: Arc::default(),
            expected: Mutex::default(),
            pending: Mutex::new(HashMap::new()),
            question_wait: Mutex::new(QUESTION_CONTINUATION_TIMEOUT),
            runs: Mutex::new(HashMap::new()),
            task_dir: Mutex::new(woken::task_dir()),
            attached: Mutex::default(),
            current: Mutex::default(),
            looped: Mutex::default(),
            skills: Mutex::new(HashMap::new()),
            claude_skills: None,
            jcode_home: None,
            import_line: Mutex::new(None),
            inputs: Mutex::new(HashMap::new()),
            restoring: Mutex::new(HashSet::new()),
            plan_modes: Mutex::new(HashMap::new()),
            cooldowns: CooldownTable::new(),
            advisor_failures: advisor::Failures::default(),
            skill_runs: Mutex::new(HashMap::new()),
            modes: Mutex::new(HashMap::new()),
            runtime_providers: Mutex::new(HashMap::new()),
            switching: Mutex::new(()),
            plan_approvals: Mutex::new(HashMap::new()),
            visibility: Mutex::new(VisibilitySettings::default()),
            output_selection: Mutex::default(),
            turn_seq: AtomicU64::new(0),
            closing: AtomicBool::new(false),
        }
    }
}

const SDK_MINIMAL_TOOLS: &[&str] = &[
    "bash",
    "read",
    "write",
    "edit",
    "replace",
    "apply_patch",
    "agentgrep",
    "ls",
];

/// The picker rows for the Providers jcode reports.
fn provider_views(statuses: &[jcode::ProviderStatus]) -> Vec<ProviderView> {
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
        login_command: if any_available {
            String::new()
        } else {
            "eht login".to_string()
        },
    }];
    for wanted in [true, false] {
        views.extend(
            statuses
                .iter()
                .filter(|p| p.available == wanted && p.id != AUTO_PROVIDER)
                .map(|p| ProviderView {
                    id: p.id.clone(),
                    display_name: p.display_name.clone(),
                    status: if p.available {
                        format!(
                            "{}; jcode-sdk cannot bind a new session to this Provider",
                            p.status
                        )
                    } else {
                        p.status.clone()
                    },
                    available: p.available,
                    capabilities: JCODE_CAPABILITIES,
                    login_command: format!("eht login {}", p.id),
                }),
        );
    }
    views
}

fn provider_matches_runtime(provider_id: &str, runtime_provider: &str) -> bool {
    provider_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .eq(runtime_provider
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|ch| ch.to_ascii_lowercase()))
}

/// Configure session-local EHT tools. Plan Mode verifies its safe allowlist;
/// ordinary turns inherit the runtime's default built-in inventory.
fn configure_session_tools(
    client: &JcodeClient,
    native_ref: &str,
    tools: &[EhtTool],
    plan_mode: bool,
    of_loop: bool,
) -> Result<()> {
    let blocked = tools::blocked(of_loop);
    let custom = tools
        .iter()
        .map(|tool| {
            let parameters = tool
                .input_schema
                .as_object()
                .cloned()
                .ok_or_else(|| anyhow!("custom tool {} schema must be an object", tool.name))?;
            Ok(SessionToolDefinition {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let (enabled, disabled) = if plan_mode {
        let available = held::list_tools(client, native_ref)?;
        let mut names: Vec<String> = available
            .iter()
            .filter(|tool| SDK_MINIMAL_TOOLS.contains(&tool.name.as_str()))
            .filter(|tool| !plan_mode::PLAN_MODE_DISABLED_TOOLS.contains(&tool.name.as_str()))
            .map(|tool| tool.name.clone())
            .collect();
        names.extend(custom.iter().map(|tool| tool.name.clone()));
        (
            Some(names),
            plan_mode::PLAN_MODE_DISABLED_TOOLS
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
        )
    } else {
        (None, Vec::new())
    };
    let mut disabled = disabled;
    disabled.extend(blocked.iter().map(ToString::to_string));

    client.configure_tools(
        native_ref,
        ToolConfiguration {
            enabled,
            disabled,
            custom,
        },
    )?;
    let effective = held::list_tools(client, native_ref)?;
    let names: Vec<&str> = effective.iter().map(|tool| tool.name.as_str()).collect();
    if let Some(tool) = tools
        .iter()
        .find(|tool| !names.contains(&tool.name.as_str()))
    {
        bail!(
            "the jcode harness did not expose EHT custom tool {}",
            tool.name
        );
    }
    if let Some(name) = blocked.iter().find(|name| names.contains(name)) {
        bail!("the jcode harness left the blocked tool {name} enabled");
    }
    if plan_mode
        && let Some(name) = plan_mode::PLAN_MODE_DISABLED_TOOLS
            .iter()
            .find(|name| names.contains(name))
    {
        bail!("Plan Mode configuration left mutating tool {name} enabled");
    }
    Ok(())
}

/// Sent to clear an effort override. jcode's harness API rejects an empty
/// string; the Claude and `OpenAI` providers trim a space to nothing.
const CLEAR_EFFORT: &str = " ";

/// Whether [`CLEAR_EFFORT`] is known to clear an override on this runtime
/// Provider.
fn clears_with_blank(provider: &str) -> bool {
    ["claude", "anthropic", "anthropicapi", "openai", "openaiapi"]
        .iter()
        .any(|known| provider_matches_runtime(known, provider))
}

/// Put the effort that applies on the native session: the Session's choice,
/// else the model spec's, else the config's. With none, an override sent earlier
/// is cleared where that works; a failure to clear is only logged.
fn apply_effort(
    inner: &Inner,
    client: &JcodeClient,
    native_ref: &str,
    session: &Session,
    config: &Config,
) -> Result<()> {
    let effort = session
        .reasoning_effort
        .or(session.model_effort)
        .or(config.models.reasoning_effort);
    let sent = put_effort(client, native_ref, effort, session.effort_sent)?;
    if effort.is_some() || sent != session.effort_sent {
        inner.sessions.set_effort_sent(&session.id, sent)?;
    }
    Ok(())
}

/// Send `effort`, or with none clear an override sent earlier where that works.
/// Returns whether an override is on the native session now.
fn put_effort(
    client: &JcodeClient,
    native_ref: &str,
    effort: Option<ReasoningEffort>,
    effort_sent: bool,
) -> Result<bool> {
    if let Some(effort) = effort {
        client.set_reasoning_effort(native_ref, effort.as_str())?;
        return Ok(true);
    }
    if effort_sent
        && client
            .get_runtime_info(native_ref)
            .ok()
            .and_then(|runtime| runtime.provider)
            .is_some_and(|provider| clears_with_blank(&provider))
    {
        match client.set_reasoning_effort(native_ref, CLEAR_EFFORT) {
            Ok(()) => return Ok(false),
            Err(error) => tracing::warn!(%error, "could not clear the reasoning effort"),
        }
    }
    Ok(effort_sent)
}

/// Run `attach` until jcode has freed the runtime of the connection before.
///
/// jcode 1.11.7 refuses in two ways until then. The second comes when it cannot
/// lock the Session's agent to read its working directory, and says so although
/// the Session is there. A Session that cannot be loaded is refused in other
/// words, which are not asked again.
fn after_release(mut attach: impl FnMut() -> Result<()>) -> Result<()> {
    const NOT_YET: [&str; 2] = [
        "still has a runtime owner",
        "or session has no working directory",
    ];
    let deadline = Instant::now() + ATTACH_LINGER;
    loop {
        match attach() {
            Err(error)
                if NOT_YET
                    .iter()
                    .any(|refusal| format!("{error:#}").contains(refusal))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

/// Attach/create, configure, and run one SDK turn. All blocking calls happen on
/// the app's existing worker-thread boundary.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one turn's setup stays together with the context it starts from"
)]
fn drive_turn(
    inner: &Arc<Inner>,
    session_id: &str,
    turn: u64,
    session: &Session,
    prompt: &str,
    skill: Option<&str>,
    plan_mode: bool,
    control: &Arc<RunControl>,
    config: &Config,
) -> Result<()> {
    // First, so that nothing the daemon starts meanwhile goes unread. Dropped
    // with every error, which closes the connection.
    let attached = inner.take_attached(session_id);
    if control.of_loop {
        lock(&inner.looped).insert(session_id.to_string());
    }
    inner.require_trust(&session.workspace.path)?;
    let attached = attached.filter(|(slot, _)| slot.native_ref == session.native_ref);
    let mut attached_planning = None;
    let mut kept = None;
    // `session` carries the turn's own model, as a planning turn chose it; only
    // the native ref can differ after attaching.
    let (client, session, stored_model) = if let Some((slot, feed)) = attached {
        attached_planning = Some(slot.planning);
        kept = Some(feed);
        let stored = inner.require_session(session_id)?;
        let session = Session {
            effort_sent: stored.effort_sent,
            ..session.clone()
        };
        (slot.client, session, stored.model)
    } else if session.native_ref.is_empty() {
        ((inner.connect)()?, session.clone(), session.model.clone())
    } else {
        let (client, stored) = inner.attach_native(session_id)?;
        // The turn owns it from here: its tools go with the connection.
        lock(&inner.recent).remove(session_id);
        let session = Session {
            native_ref: stored.native_ref,
            effort_sent: stored.effort_sent,
            ..session.clone()
        };
        (client, session, stored.model)
    };
    require_session_tools(&client)?;

    let (native_ref, feed) = if session.native_ref.is_empty() {
        let native = client.create_session_with_options(CreateSessionOptions {
            working_dir: Some(session.workspace.path.to_string_lossy().into_owned()),
            ..CreateSessionOptions::default()
        })?;
        let native_ref = native.session_id;
        control.install(client.clone(), native_ref.clone());
        inner.sessions.set_native_ref(session_id, &native_ref)?;
        inner.emit_sessions();
        let feed = Feed::open(&client, &native_ref)?;
        (native_ref, feed)
    } else {
        let native_ref = session.native_ref.clone();
        let feed = match kept {
            Some(feed) => feed,
            None => Feed::open(&client, &native_ref)?,
        };
        control.install(client.clone(), native_ref.clone());
        (native_ref, feed)
    };
    let mut feed = Some(feed);
    let tools: Arc<[EhtTool]> = build_tools(inner, session_id, config).into();
    if let Some(planned) = attached_planning {
        let of_daemon = DaemonTurn {
            inner,
            session_id,
            turn,
            control,
            client: &client,
            native_ref: &native_ref,
            tools: &tools,
            config,
            workspace: &session.workspace.path,
        };
        // The daemon may be in a turn of its own: it goes first, shown here.
        let early = feed
            .as_mut()
            .map(|feed| std::mem::take(&mut feed.backlog))
            .unwrap_or_default();
        let started = early.iter().any(woken::is_turn_activity);
        if started && !of_daemon.run(&mut feed, early, plan_mode && !planned)? {
            return Ok(());
        }
        // One whose first event is still on its way shows as a refusal. Asked
        // now, before any request that would wait for that turn.
        while !control.is_cancelled() {
            match configure_session_tools(&client, &native_ref, &tools, plan_mode, control.of_loop)
            {
                Ok(()) => break,
                Err(error) if woken::is_busy_refusal(&error) => {
                    if !of_daemon.run(&mut feed, VecDeque::new(), plan_mode && !planned)? {
                        return Ok(());
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
    if control.is_cancelled() {
        inner.finish_turn(session_id, turn, SessionStatus::Idle)?;
        return Ok(());
    }

    // So that a Session without a model leaves the plan model again.
    if stored_model.is_none() && session.model.is_some() {
        inner.remember_runtime_model(&client, &session, &native_ref)?;
    }
    let configured = config.models.fallback.as_deref().unwrap_or_default();
    // A fallback switch stays on the native session, so say the model again.
    if let Some(model) = session
        .model
        .as_deref()
        .or(session.runtime_model.as_deref())
        && let Err(error) = client.set_model(&native_ref, model)
        && configured.is_empty()
    {
        return Err(error.into());
    }
    // With fallback, each attempt applies its own model's effort.
    if configured.is_empty() {
        apply_effort(inner, &client, &native_ref, &session, config)?;
    }
    let mut runtime = client.get_runtime_info(&native_ref)?;
    if session.provider != AUTO_PROVIDER
        && let Some(actual) = runtime.provider.as_deref()
        && !provider_matches_runtime(&session.provider, actual)
    {
        bail!(
            "EHT selected Provider \"{}\", but the jcode SDK session is using \"{actual}\"; the SDK cannot bind a session to the selected Provider",
            session.provider
        );
    }

    let primary = match session.model.clone() {
        Some(model) => Some(model),
        None if !configured.is_empty() => fallback::runtime_model(&client, &native_ref)?,
        None => None,
    }
    .map(|model| ModelSpec {
        model,
        effort: session.model_effort,
    });
    let mut fallback = primary.and_then(|primary| {
        Fallback::new(
            session_id,
            primary,
            configured,
            config,
            prompt,
            Arc::clone(&tools),
            plan_mode,
        )
    });
    let mut note = None;
    if let Some(fallback) = &mut fallback {
        inner.start_fallback(&client, &session, &native_ref, fallback)?;
        runtime = client.get_runtime_info(&native_ref)?;
        note = fallback.note();
    } else if !configured.is_empty() {
        // The runtime names no model, so there is nothing to fall back from.
        apply_effort(inner, &client, &native_ref, &session, config)?;
        runtime = client.get_runtime_info(&native_ref)?;
    }
    inner.remember_provider(session_id, runtime.provider.as_deref());
    woken::after_the_old_owner(|| {
        configure_session_tools(&client, &native_ref, &tools, plan_mode, control.of_loop)
    })
    .map_err(|error| inner.explain_refusal(&session.workspace.path, &native_ref, error))?;
    {
        let runs = lock(&inner.runs);
        if runs.get(session_id).is_none_or(|run| run.turn != turn) {
            return Ok(());
        }
        inner.sink.emit(
            "runtime.info",
            json!({
                "sessionRef": native_ref,
                "provider": runtime.provider,
                "model": runtime.model,
                "effort": runtime.reasoning_effort,
                "planMode": plan_mode,
                "note": note,
            }),
        );
    }
    // Last thing before sending, so that a deleted skill is not sent.
    let mut loaded = None;
    if let Some(name) = skill {
        match inner.load_skill(&client, &native_ref, &session, control, name) {
            Ok(call) => {
                *lock(&control.reminder) = Some(call.reminder);
                loaded = Some(call.line);
            }
            Err(error) => {
                inner.return_inputs(session_id, |queue| queue.refuse(turn));
                inner.emit_stream_error(&native_ref, format!("/{name} was not sent: {error:#}"));
                inner.finish_turn(session_id, turn, SessionStatus::Idle)?;
                return Ok(());
            }
        }
    }
    if let Some(monitor) = &control.monitor
        && !inner.monitors.may_deliver(monitor)
    {
        inner.return_inputs(session_id, |queue| queue.refuse(turn));
        inner.finish_turn(session_id, turn, SessionStatus::Idle)?;
        return Ok(());
    }
    if !control.send_message(prompt)? {
        inner.finish_turn(session_id, turn, SessionStatus::Idle)?;
        return Ok(());
    }
    inner.prompt_sent(session_id);
    let started = inner.with_inputs(session_id, |queue| queue.started(turn));
    inner.inputs_delivered(session_id, &started);
    if let Some(line) = loaded {
        inner.sink.emit(
            "skill.loaded",
            json!({"sessionRef": native_ref, "text": line}),
        );
    }
    inner.open_steering(session_id, control);

    tracing::info!(session_id, turn, native_ref, "jcode SDK turn started");
    inner.pump(
        session_id,
        turn,
        control,
        &client,
        &native_ref,
        &mut feed,
        VecDeque::new(),
        &tools,
        config,
        &session.workspace.path,
        fallback,
        PumpMode::RetireRun,
    );
    inner.after_pump(session_id, control.of_loop);
    Ok(())
}

/// A turn that the daemon started, found by a turn of EHT before it sent its own
/// message.
struct DaemonTurn<'a> {
    inner: &'a Arc<Inner>,
    session_id: &'a str,
    turn: u64,
    control: &'a Arc<RunControl>,
    client: &'a JcodeClient,
    native_ref: &'a str,
    tools: &'a [EhtTool],
    config: &'a Config,
    workspace: &'a std::path::Path,
}

impl DaemonTurn<'_> {
    /// Show and serve it to its end; with `stop`, cancel it, as its tools are
    /// looser than what the user asks for now. False when this turn is over too.
    fn run(&self, feed: &mut Option<Feed>, early: VecDeque<ApiEvent>, stop: bool) -> Result<bool> {
        self.inner.announce_woken(self.native_ref);
        self.control.adopt();
        if stop {
            self.client.cancel(self.native_ref)?;
        }
        self.inner.open_steering(self.session_id, self.control);
        self.inner.pump(
            self.session_id,
            self.turn,
            self.control,
            self.client,
            self.native_ref,
            feed,
            early,
            self.tools,
            self.config,
            self.workspace,
            None,
            PumpMode::AdoptedDaemon { stopped: stop },
        );
        self.control.release();
        Ok(self.inner.is_current_turn(self.session_id, self.turn))
    }
}

/// Build EHT's session-scoped custom tool handlers.
#[allow(clippy::too_many_lines)]
fn build_tools(inner: &Arc<Inner>, session_id: &str, config: &Config) -> Vec<EhtTool> {
    let html = Arc::clone(inner);
    let html_session = session_id.to_string();
    let question = Arc::clone(inner);
    let question_session = session_id.to_string();
    let plan = Arc::clone(inner);
    let plan_session = session_id.to_string();
    let mut list = vec![
        tools::html_tool(move |blocks: Vec<GridBlock>| {
            let session_ref = html.session_ref(&html_session);
            let browser_url = html.browser_server().map(|server| {
                server.publish(&session_ref, Page::Html(card_document(&blocks)));
                server.card_url(&session_ref)
            });
            html.sink.emit(
                "tool.html",
                json!({
                    "sessionRef": session_ref,
                    "blocks": blocks,
                    "browserUrl": browser_url,
                }),
            );
        }),
        tools::question_tool(move |q: Question| question.ask_question(&question_session, q)),
        {
            let monitor = Arc::clone(inner);
            let monitor_session = session_id.to_string();
            crate::monitor::tool(move |request| {
                monitor.run_monitor_tool(&monitor_session, &request)
            })
        },
        plan_mode::plan_tool(move |proposal: PlanProposal| {
            plan.present_plan(&plan_session, proposal)
        }),
        {
            let sub = Arc::clone(inner);
            let sub_session = session_id.to_string();
            crate::subagent::subagent_tool(move |task| sub.run_subagent_task(&sub_session, task))
        },
    ];
    // `eht_spec` is registered only when a gate is on: the schema otherwise
    // costs prompt tokens in every session without ever being usable.
    let spec_enabled = config.modes.quint.unwrap_or(false) || config.modes.alloy.unwrap_or(false);
    if spec_enabled {
        let spec = Arc::clone(inner);
        let spec_session = session_id.to_string();
        list.push(crate::spec_review::spec_tool(move |input| {
            spec.present_spec(&spec_session, &input)
        }));
    }
    {
        let wf = Arc::clone(inner);
        let wf_session = session_id.to_string();
        list.push(EhtTool {
            name: EHT_WORKFLOW_TOOL.to_string(),
            description: concat!(
                "Run a dynamic workflow: JavaScript orchestrating concurrent `agent()` ",
                "subagent calls. The script starts with `export const meta` and is ",
                "user-approved before it runs. Deterministic only: no Date.now, ",
                "Math.random, bare new Date(), or import()."
            )
            .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["script"],
                "properties": {
                    "script": {"type": "string", "description": "The workflow source"},
                    "name": {"type": "string", "description": "A saved workflow name instead of inline source"},
                    "args": {"type": "object", "description": "The `args` global"}
                }
            }),
            handler: Arc::new(move |input| {
                let args = input.get("args").cloned().unwrap_or_else(|| json!({}));
                let inline = input.get("script").and_then(Value::as_str);
                let source = match (inline, input.get("name").and_then(Value::as_str)) {
                    (Some(script), _) => script.to_string(),
                    (None, Some(name)) => {
                        let session = wf
                            .sessions
                            .get(&wf_session)
                            .ok_or_else(|| format!("no Session with id {wf_session}"))?;
                        crate::workflow::load_named(
                            name,
                            &session.workspace.path,
                            wf.config_dir.as_deref(),
                        )?
                    }
                    _ => return Err("eht_workflow needs `script` or `name`".to_string()),
                };
                wf.run_workflow_tool(&wf_session, &source, &args)
            }),
        });
    }
    if lock(&inner.skill_runs)
        .get(session_id)
        .is_some_and(|run| *lock(&run.phase) == RunPhase::Active)
    {
        let state = Arc::clone(inner);
        let state_session = session_id.to_string();
        list.push(EhtTool {
            name: "eht_state_update".to_string(),
            description: concat!(
                "End the current SKILL.state step: apply an RFC 7396 merge patch to the ",
                "structured state and report the step status. The patch is validated against ",
                "the state schema; an invalid patch is rejected and never changes the state."
            )
            .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["state_patch", "status"],
                "properties": {
                    "state_patch": {"type": "object"},
                    "status": {"enum": ["continue", "done", "blocked"]}
                }
            }),
            handler: Arc::new(move |input| handle_state_update(&state, &state_session, &input)),
        });
    }
    list
}

/// The `eht_state_update` handler: validate, apply, audit — or count a retry.
/// Runs the configured finish gates (`modes.finish` shell commands) in the
/// Session workspace. `None` means no gates or all green; `Some` is the
/// user-readable failure feedback for the model.
fn finish_gate_failure(inner: &Inner, session_id: &str) -> Option<String> {
    let session = inner.sessions.get(session_id)?;
    let cfg = match inner.config_for(session_id, &session.workspace.path) {
        Ok(cfg) => cfg,
        Err(error) => {
            return Some(format!(
                "finish gate could not read its config: {error:#}\nThe run is NOT done."
            ));
        }
    };
    for command in cfg.modes.finish.iter().flatten() {
        let mut shell = std::process::Command::new("sh");
        shell
            .arg("-c")
            .arg(command)
            .current_dir(&session.workspace.path);
        let timeout = std::time::Duration::from_secs(600);
        let outcome = match crate::spec_review::run_bounded(shell, timeout) {
            Ok(outcome) => outcome,
            Err(error) => {
                return Some(format!(
                    "finish gate could not run: {error}\nThe run is NOT done."
                ));
            }
        };
        if outcome.exit == Some(0) {
            continue;
        }
        let excerpt = format!("{}{}", outcome.stdout, outcome.stderr);
        let excerpt: String = excerpt.chars().take(4096).collect();
        return Some(format!(
            "finish gate failed ({}): {}\n\
             The run is NOT done — fix the problem and call eht_state_update again.\n{excerpt}",
            if outcome.timed_out {
                "timed out".to_string()
            } else {
                format!("exit {:?}", outcome.exit)
            },
            command
        ));
    }
    None
}

fn handle_state_update(
    inner: &Arc<Inner>,
    session_id: &str,
    input: &Value,
) -> Result<Value, String> {
    let Some(run) = lock(&inner.skill_runs).get(session_id).cloned() else {
        return Err("no active skill run on this Session".to_string());
    };
    if *lock(&run.phase) != RunPhase::Active {
        return Err("the skill run is not active".to_string());
    }
    let patch = input
        .get("state_patch")
        .cloned()
        .ok_or_else(|| "missing state_patch".to_string())?;
    let status = match input.get("status").and_then(Value::as_str) {
        Some("continue") => StepStatus::Continue,
        Some("done") => StepStatus::Done,
        Some("blocked") => StepStatus::Blocked,
        other => return Err(format!("invalid status: {other:?}")),
    };
    match run.store.apply(&patch) {
        Ok(_) => {
            // A done report is accepted only with the finish gate green; the
            // patch itself is already applied either way (PR7).
            if status == StepStatus::Done
                && let Some(feedback) = finish_gate_failure(inner, session_id)
            {
                let retries = run.retries.fetch_add(1, Ordering::Relaxed) + 1;
                if retries >= crate::skill_state::MAX_RETRIES {
                    *lock(&run.phase) = RunPhase::Blocked;
                    inner.emit_skill_state(session_id, &run);
                    return Err(format!(
                        "{feedback}\nretry budget exhausted — the run is blocked"
                    ));
                }
                *lock(&run.updated_this_turn) = true;
                // An earlier `done` of this turn no longer holds.
                *lock(&run.last_status) = None;
                return Err(feedback);
            }
            // The advisor reviews the completed run for reference before it
            // closes (PR9); failure never blocks completion.
            let advisor = if status == StepStatus::Done {
                inner.sessions.get(session_id).and_then(|session| {
                    let state = run.store.state().unwrap_or_default();
                    inner.advisor_opinion(
                        session_id,
                        &session.workspace.path,
                        &session.native_ref,
                        "the completed work before it closes",
                        &serde_json::to_string_pretty(&state).unwrap_or_default(),
                    )
                })
            } else {
                None
            };
            *lock(&run.updated_this_turn) = true;
            *lock(&run.last_status) = Some(status);
            inner.emit_skill_state(session_id, &run);
            Ok(json!({
                "applied": true,
                "status": status.as_str(),
                "advisor": advisor,
            }))
        }
        Err(error) => {
            let retries = run.retries.fetch_add(1, Ordering::Relaxed) + 1;
            if retries >= crate::skill_state::MAX_RETRIES {
                *lock(&run.phase) = RunPhase::Blocked;
                inner.emit_skill_state(session_id, &run);
                Err(format!(
                    "{error}; retry budget exhausted — the run is blocked"
                ))
            } else {
                Err(format!(
                    "{error}; the state is unchanged — fix the patch and call eht_state_update again"
                ))
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "test-only seams")]
impl EhtApp {
    fn new_for_tests(sink: Arc<dyn EventSink>) -> Self {
        let connect: JcodeConnector = Arc::new(|| bail!("test has no SDK harness"));
        Self {
            inner: Arc::new(Inner::new(
                sink,
                connect,
                None,
                crate::dirs::test_state_root(),
            )),
        }
    }

    fn new_for_tests_with_client(sink: Arc<dyn EventSink>, client: JcodeClient) -> Self {
        let connect: JcodeConnector = Arc::new(move || Ok(client.clone()));
        Self {
            inner: Arc::new(Inner::new(
                sink,
                connect,
                None,
                crate::dirs::test_state_root(),
            )),
        }
    }

    /// Test seam: a Session in a known status without the CLI auth probe.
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

    fn tool(&self, name: &str, session_id: &str) -> EhtTool {
        build_tools(&self.inner, session_id, &Config::default())
            .into_iter()
            .find(|tool| tool.name == name)
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    #[cfg(unix)]
    mod advisor;
    #[cfg(unix)]
    mod attach_release;
    mod config;
    #[cfg(unix)]
    mod effort;
    #[cfg(unix)]
    mod fallback;
    mod history;
    #[cfg(unix)]
    mod loop_mbt;
    #[cfg(unix)]
    mod loop_run;
    #[cfg(unix)]
    mod monitor;
    #[cfg(unix)]
    mod monitor_mbt;
    #[cfg(unix)]
    mod permission;
    #[cfg(unix)]
    mod questions;
    #[cfg(unix)]
    mod session_mbt;
    #[cfg(unix)]
    mod skill_calls;
    #[cfg(unix)]
    mod skills_mbt;
    #[cfg(unix)]
    mod steering;
    #[cfg(unix)]
    mod subagent_fallback;
    #[cfg(unix)]
    mod trust;
    #[cfg(unix)]
    mod woken;
    #[cfg(unix)]
    mod woken_mbt;
    mod workflow_mbt;

    use super::*;
    use crate::testharness::FakeHarness;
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

    #[test]
    fn output_pane_observes_questions_before_the_dock_frame() {
        let h = harness();
        let answer: Arc<QuestionAnswer> = Arc::default();
        lock(&h.app.inner.pending).insert(
            "q".into(),
            PendingQuestion {
                request_id: "q".into(),
                session_id: "s".into(),
                session_ref: "native-s".into(),
                image_png: None,
                question: "Continue?".into(),
                options: None,
                answer: Arc::clone(&answer),
                permission: None,
                approval: None,
            },
        );
        assert_eq!(h.sink.payloads("tool.question"), Vec::<Value>::new());
        assert!(h.app.output_question_pending(None));
        assert!(h.app.output_question_pending(Some("q")));
        assert!(!h.app.output_question_pending(Some("different request")));
        assert!(answer.complete(Ok("yes".into())));
        assert!(!h.app.output_question_pending(None));
        assert!(!h.app.output_question_pending(Some("q")));
    }

    #[test]
    fn output_pane_only_suppresses_the_first_turn_of_a_stopped_daemon() {
        let stopped = PumpMode::AdoptedDaemon { stopped: true };
        assert!(!stopped.can_publish());
        assert!(stopped.following().can_publish());
        assert!(matches!(
            stopped.following(),
            PumpMode::AdoptedDaemon { .. }
        ));
    }

    #[test]
    fn output_pane_orders_adopted_daemon_and_submitted_replies_in_one_run() {
        let h = harness();
        h.app.select_output(4, Some("s"));
        let control = RunControl {
            output_generation: Some(4),
            ..RunControl::default()
        };
        let commit = |text| h.app.inner.commit_output("s", "native", 11, &control, text);
        commit(Some("daemon".into()));
        commit(None);
        commit(Some("submitted".into()));
        let replies = h.sink.payloads("output.commit");
        assert_eq!(replies[0]["text"], "daemon");
        assert_eq!(replies[1]["text"], "submitted");
        assert_eq!(replies[0]["turn"], replies[1]["turn"]);
        assert_eq!(replies[0]["part"], 0);
        assert_eq!(replies[1]["part"], 1);
    }

    /// Blocks until `cond` holds, so the tests never sleep a fixed duration.
    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition never became true");
    }

    fn ask(app: &Arc<EhtApp>, session_id: &str) -> std::thread::JoinHandle<Result<Value, String>> {
        let tool = app.tool(tools::EHT_QUESTION_TOOL, session_id);
        std::thread::spawn(move || {
            (tool.handler)(json!({ "question": "ship it?", "options": ["yes", "no"] }))
        })
    }

    #[cfg(unix)]
    fn scripted_turn(
        prompt: &str,
        provider: &str,
        cutoff: Option<&str>,
    ) -> crate::tui::model::Model {
        let fake = FakeHarness::start();
        lock(&fake.state).runtime_provider = Some(provider.into());
        let sink = Arc::new(Recorder::default());
        let app = EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        );
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        app.send_prompt(&session.id, prompt).unwrap();
        wait_until(|| {
            sink.payloads("sessions").last().is_some_and(|payload| {
                matches!(
                    payload["sessions"][0]["status"].as_str(),
                    Some("idle" | "error")
                )
            }) && !sink.payloads("stream").is_empty()
        });
        let mut model =
            crate::tui::model::Model::new("/workspace".into(), VisibilitySettings::default());
        for (event, payload) in &*lock(&sink.events) {
            model.apply_event(event, payload);
            if cutoff.is_some_and(|text| payload["text"] == text) {
                break;
            }
        }
        model
    }

    #[cfg(unix)]
    use crate::tui::view::test_support::{rows as screen_rows, snapshot as render_turn};

    /// An app on the fake runtime that opens a connection per use, as EHT
    /// does, with one new Session that has no prompt yet.
    #[cfg(unix)]
    fn new_unprompted_session() -> (FakeHarness, Arc<EhtApp>, SessionView, tempfile::TempDir) {
        let fake = FakeHarness::start();
        lock(&fake.state).forgets_unsent = true;
        let dir = tempfile::tempdir().unwrap();
        let app = app_on(&fake);
        let session = app
            .create_native_session(AUTO_PROVIDER, dir.path().to_str().unwrap())
            .unwrap();
        (fake, app, session, dir)
    }

    #[cfg(unix)]
    fn app_on(fake: &FakeHarness) -> Arc<EhtApp> {
        app_with_sink(fake, Arc::new(Recorder::default()))
    }

    /// Like the real app, and unlike `new_for_tests_with_client`, this one
    /// connects anew for every turn.
    #[cfg(unix)]
    fn app_with_sink(fake: &FakeHarness, sink: Arc<Recorder>) -> Arc<EhtApp> {
        let socket = fake.socket().to_path_buf();
        let connect: JcodeConnector = Arc::new(move || Ok(crate::testharness::connect_to(&socket)));
        Arc::new(EhtApp {
            inner: Arc::new(Inner::new(
                sink,
                connect,
                None,
                crate::dirs::test_state_root(),
            )),
        })
    }

    #[cfg(unix)]
    fn send_and_settle(fake: &FakeHarness, app: &Arc<EhtApp>, session_id: &str) {
        let before = lock(&fake.state).sent_sessions.len();
        app.send_prompt(session_id, "hello").unwrap();
        wait_until(|| {
            lock(&fake.state).sent_sessions.len() > before
                && app.require_session(session_id).unwrap().status != SessionStatus::Running
        });
        assert_eq!(
            app.require_session(session_id).unwrap().status,
            SessionStatus::Idle
        );
    }

    /// The fake harness, unlike jcode, drops an unprompted session as soon as
    /// its last connection closes, which stands for any wait.
    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn mcp_status_comes_from_mcp_ready_and_the_listed_tools() {
        use crate::mcp::{Status, tests::Fixture};

        let fixture = Fixture::new(
            r#"echo '[{"name":"bad","transport":"stdio","enabled":true},
                      {"name":"good","transport":"stdio","enabled":true}]'"#,
        );
        let fake = FakeHarness::start();
        {
            let mut state = fake.state.lock().unwrap();
            state.mcp_tools = vec!["mcp__good__one".into(), "mcp__good__two".into()];
            state.mcp_failed = Some(vec!["bad".into()]);
        }
        let app = app_on(&fake);
        let session = app
            .create_native_session(AUTO_PROVIDER, &fixture.workspace.to_string_lossy())
            .unwrap();
        let statuses = |session_id| {
            let overview = app
                .mcp_overview(&fixture.env, &fixture.workspace, session_id)
                .unwrap();
            overview
                .servers
                .iter()
                .map(|server| server.status)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            statuses(Some(session.id.as_str())),
            [Status::Failed, Status::Connected(2)]
        );
        assert_eq!(statuses(None), [Status::Unknown, Status::Unknown]);
    }

    #[cfg(unix)]
    #[test]
    fn mcp_runs_no_jcode_in_an_untrusted_folder() {
        use crate::mcp::tests::Fixture;

        let fixture = Fixture::new("touch \"$0.ran\"; echo '[]'");
        fixture.write(
            "ws/.mcp.json",
            r#"{"mcpServers":{"a":{"command":"run-me"}}}"#,
        );
        let fake = FakeHarness::start();
        let app = app_on(&fake);
        let (env, workspace) = (&fixture.env, &fixture.workspace);
        assert!(app.mcp_overview(env, workspace, None).is_err());
        assert!(app.mcp_test(env, workspace, "a").is_err());
        assert!(app.mcp_logout(env, workspace, "a").is_err());
        assert!(app.mcp_login_command(env, workspace, "a").is_err());
        assert!(!fixture.dir.path().join("jcode.ran").exists());
    }

    #[test]
    fn a_new_session_outlives_the_wait_for_its_first_prompt() {
        let (fake, app, session, _dir) = new_unprompted_session();
        app.set_model(&session.id, "model-x").unwrap();

        send_and_settle(&fake, &app, &session.id);

        assert_eq!(
            app.require_session(&session.id).unwrap().native_ref,
            session.native_ref
        );
        assert_eq!(lock(&fake.state).models_set, ["model-x"]);
        // Stored now, so the connection is not held any longer.
        assert!(lock(&app.inner.unsent).is_empty());
        send_and_settle(&fake, &app, &session.id);
    }

    #[cfg(unix)]
    #[test]
    fn a_restarted_daemon_gets_a_new_native_session_with_the_same_settings() {
        let (fake, app, session, _dir) = new_unprompted_session();
        app.set_model(&session.id, "model-x").unwrap();
        app.set_run_options(&session.id, false, Some(ReasoningEffort::Low))
            .unwrap();
        app.set_plan_mode(&session.id, true).unwrap();
        fake.restart_daemon();

        send_and_settle(&fake, &app, &session.id);

        let now = app.require_session(&session.id).unwrap();
        assert_ne!(now.native_ref, session.native_ref);
        assert_eq!(now.reasoning_effort, Some(ReasoningEffort::Low));
        let state = lock(&fake.state);
        assert_eq!(state.models_set, ["model-x"]);
        let allowed = state.configuration.as_ref().unwrap().enabled.clone();
        assert!(!allowed.unwrap().iter().any(|tool| tool == "write"));
    }

    /// `eht --continue` onto a Session that an earlier run left without a
    /// prompt, from an index that does or does not record that.
    #[cfg(unix)]
    #[test]
    fn resuming_an_unprompted_session_of_an_earlier_run_makes_it_usable() {
        for recorded in [true, false] {
            let (fake, first, session, dir) = new_unprompted_session();
            drop(first);
            if !recorded {
                let index =
                    crate::dirs::workspace_state_dir(&crate::dirs::test_state_root(), dir.path())
                        .join("sessions.json");
                let text = std::fs::read_to_string(&index).unwrap();
                let mut entries: Vec<Value> = serde_json::from_str(&text).unwrap();
                assert!(
                    entries[0]
                        .as_object_mut()
                        .unwrap()
                        .remove("unsent")
                        .is_some()
                );
                std::fs::write(&index, serde_json::to_string(&entries).unwrap()).unwrap();
            }
            wait_until(|| lock(&fake.state).live.is_empty());
            // What jcode has stored for other sessions is not this one's.
            lock(&fake.state).history = vec![jcode_sdk::api::HistoryMessage {
                response_stats: None,
                role: "user".into(),
                content: "earlier".into(),
                tool: None,
            }];
            let app = app_on(&fake);
            app.open_workspace(dir.path().to_str().unwrap()).unwrap();

            app.resume_session(&session.id).unwrap();
            // Still without a prompt, so still held for the next wait.
            assert_eq!(app.require_session(&session.id).unwrap().unsent, Some(true));
            assert!(lock(&app.inner.unsent).contains_key(&session.id));
            send_and_settle(&fake, &app, &session.id);

            assert_ne!(
                app.require_session(&session.id).unwrap().native_ref,
                session.native_ref,
                "recorded: {recorded}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_session_that_had_a_prompt_is_never_replaced() {
        let (fake, app, session, _dir) = new_unprompted_session();
        send_and_settle(&fake, &app, &session.id);
        // jcode lost the transcript it had stored.
        lock(&fake.state).sent_sessions.clear();
        fake.restart_daemon();

        let error = app.resume_session(&session.id).unwrap_err();

        assert!(error.to_string().contains("unknown_session"), "{error:#}");
        assert_eq!(
            app.require_session(&session.id).unwrap().native_ref,
            session.native_ref
        );
    }

    #[cfg(unix)]
    #[test]
    fn interleaved_calls_keep_separate_tool_blocks_and_result_lines() {
        let model = scripted_turn("render-tools", "Anthropic API", None);
        for (width, height) in [(100, 30), (76, 24)] {
            let rows = screen_rows(&render_turn(&model, width, height));
            let screen = rows.join("\n");
            let headers: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.contains('●') && row.contains("edit"))
                .collect();
            assert_eq!(
                headers.len(),
                2,
                "{width}x{height}: expected two tool blocks:\n{screen}"
            );
            for (index, (row, header)) in headers.iter().enumerate() {
                let (path, first, second) = if header.contains("alpha.txt") {
                    ("alpha.txt", "alpha-result", "alpha-detail")
                } else {
                    ("beta.txt", "beta-result", "beta-detail")
                };
                assert!(header.contains(path), "missing assembled path: {header}");
                let end = headers.get(index + 1).map_or(rows.len(), |(next, _)| *next);
                let block = &rows[row + 1..end];
                let first_row = block.iter().position(|line| line.contains(first));
                let second_row = block.iter().position(|line| line.contains(second));
                assert!(
                    matches!((first_row, second_row), (Some(a), Some(b)) if a < b),
                    "wrong result for {path}: {block:?}"
                );
            }
            assert_eq!(screen.matches("alpha.txt").count(), 1, "{screen}");
            assert_eq!(screen.matches("beta.txt").count(), 1, "{screen}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn running_tool_and_working_status_snapshot() {
        let model = scripted_turn("render-tools", "Anthropic API", Some("applying changes"));
        for (width, height) in [(100, 30), (76, 24)] {
            let rows = screen_rows(&render_turn(&model, width, height));
            let screen = rows.join("\n");
            assert!(
                rows.iter().any(|row| row.contains('●')
                    && row.contains("alpha.txt")
                    && row.contains("edit")),
                "{screen}"
            );
            assert!(
                rows.iter()
                    .any(|row| row.contains('•') && row.contains("applying changes")),
                "{screen}"
            );
            let working = rows
                .iter()
                .find(|row| row.to_lowercase().contains("working"))
                .unwrap_or_else(|| panic!("no working line:\n{screen}"));
            let spinner = working.to_lowercase().find("working").unwrap();
            assert!(
                !working[..spinner].trim().is_empty(),
                "missing spinner: {working}"
            );
            assert!(
                working.contains("Esc to interrupt") && !working.contains("Ctrl-C"),
                "{working}"
            );
            assert!(
                working
                    .as_bytes()
                    .windows(2)
                    .any(|pair| pair[0].is_ascii_digit() && pair[1] == b's'),
                "missing seconds: {working}"
            );
            assert!(!screen.contains("alpha-result"), "{screen}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn show_and_ctrl_e_control_tool_output() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut model = scripted_turn("render-tools", "Anthropic API", None);
        let screen = |model: &_| screen_rows(&render_turn(model, 100, 30)).join("\n");
        let command = |model: &mut crate::tui::model::Model, command: &str| {
            for c in command.chars() {
                model.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
            model.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        };
        command(&mut model, "/show tool hidden");
        let hidden = screen(&model);
        assert!(
            !hidden.contains("alpha-result") && !hidden.contains("alpha.txt"),
            "{hidden}"
        );
        command(&mut model, "/show tool rolling");
        model.visibility.rolling_max_lines = 1;
        let folded = screen(&model);
        assert!(
            folded.contains("alpha-result") && !folded.contains("alpha-detail"),
            "{folded}"
        );
        model.on_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        let expanded = screen(&model);
        assert!(
            expanded.contains("alpha-result") && expanded.contains("alpha-detail"),
            "{expanded}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn edit_diff_snapshot_uses_foreground_only() {
        use ratatui::style::Color;

        let model = scripted_turn("render-diff", "Anthropic API", None);
        for (width, height) in [(100, 30), (76, 24)] {
            let buffer = render_turn(&model, width, height);
            let rows = screen_rows(&buffer);
            for (sign, line, colors) in [
                ('-', "old sentence", [Color::Red, Color::LightRed]),
                ('+', "new sentence", [Color::Green, Color::LightGreen]),
            ] {
                let (y, x) = rows
                    .iter()
                    .enumerate()
                    .find_map(|(y, row)| {
                        let byte = row.find(line)?;
                        let prefix = &row[..byte];
                        let x = prefix.chars().count();
                        let cell = &buffer[(u16::try_from(x).unwrap(), u16::try_from(y).unwrap())];
                        (prefix.trim_end().ends_with(sign) && colors.contains(&cell.fg))
                            .then_some((y, x))
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "missing colored diff line {sign}{line}:\n{}",
                            rows.join("\n")
                        )
                    });
                for col in x..x + line.len() {
                    let cell = &buffer[(u16::try_from(col).unwrap(), u16::try_from(y).unwrap())];
                    assert!(
                        colors.contains(&cell.fg),
                        "wrong foreground for {line}: {cell:?}"
                    );
                    assert_eq!(
                        cell.bg,
                        Color::Reset,
                        "diff cannot set a background: {line}"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn abnormal_stop_snapshot_is_marked_as_failure_not_assistant_output() {
        let model = scripted_turn("render-stop", "Anthropic API", None);
        for (width, height) in [(100, 30), (76, 24)] {
            let rows = screen_rows(&render_turn(&model, width, height));
            assert!(
                rows.iter().any(|row| row.trim_start().starts_with('✗')
                    && row.contains("provider rejected request")),
                "{}",
                rows.join("\n")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn subagent_is_a_named_agent_block() {
        let model = scripted_turn("use a subagent", "Anthropic API", None);
        let rows = screen_rows(&render_turn(&model, 100, 30));
        assert!(
            rows.iter().any(|row| {
                row.trim_start()
                    .strip_prefix("● agent ")
                    .is_some_and(|name_and_state| !name_and_state.trim().is_empty())
            }),
            "{}",
            rows.join("\n")
        );
    }

    #[cfg(unix)]
    fn assert_remaining_context(prompt: &str, provider: &str, percent: Option<&str>) {
        let model = scripted_turn(prompt, provider, None);
        let rows = screen_rows(&render_turn(&model, 100, 30));
        let footer = rows.last().unwrap().to_lowercase();
        if let Some(percent) = percent {
            assert!(
                footer.contains(percent) && footer.contains("context"),
                "{provider}: {footer}"
            );
        } else {
            assert!(!footer.contains("context"), "{provider}: {footer}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn anthropic_remaining_context_counts_separate_cache_tokens() {
        assert_remaining_context("render-usage", "Anthropic API", Some("55%"));
    }

    #[cfg(unix)]
    #[test]
    fn openai_remaining_context_does_not_double_count_cache_tokens() {
        assert_remaining_context("render-usage", "OpenAI", Some("70%"));
    }

    #[cfg(unix)]
    #[test]
    fn remaining_context_is_hidden_without_known_provider_or_budget() {
        assert_remaining_context("render-usage", "Unrecognized provider", None);
        assert_remaining_context("render-no-budget", "Anthropic API", None);
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers default, Plan Mode, and post-interrupt turn transitions"
    )]
    fn sdk_turns_round_trip_tools_reapply_plan_allowlist_and_cancel() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.send_prompt(&session.id, "tool question").unwrap();
        wait_until(|| !sink.payloads("tool.question").is_empty());
        let question = sink.payloads("tool.question").remove(0);
        assert_eq!(question["sessionRef"], "sdk-session");
        assert_eq!(question["question"], "Proceed?");
        assert_eq!(
            app.list_sessions()[0].status,
            SessionStatus::WaitingForInput
        );
        app.answer_question(question["requestId"].as_str().unwrap(), "yes")
            .unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        let first_turn: Vec<String> = sink
            .payloads("stream")
            .iter()
            .filter_map(|event| event["text"].as_str().map(str::to_string))
            .collect();
        assert!(first_turn.iter().any(|text| text == "before "));
        assert!(first_turn.iter().any(|text| text == "answered"));
        {
            let state = lock(&fake.state);
            assert_eq!(state.tool_results.len(), 1);
            assert_eq!(state.tool_results[0].0, "call-1");
            assert!(state.tool_results[0].1.contains("yes"));
            assert_eq!(state.tool_results[0].2, None);
        }
        {
            let state = lock(&fake.state);
            let config = state.configuration.as_ref().unwrap();
            assert!(config.enabled.is_none());
            assert_eq!(config.disabled, ["schedule"]);
            for name in [
                "bash",
                "write",
                "replace",
                "eht_html",
                "eht_question",
                "eht_plan",
            ] {
                assert!(state.effective_tools.iter().any(|tool| tool == name));
            }
        }

        app.send_prompt(&session.id, "second turn").unwrap();
        wait_until(|| {
            app.list_sessions()
                .iter()
                .any(|item| item.id == session.id && item.status == SessionStatus::Idle)
        });
        assert!(
            lock(&fake.state)
                .sent_sessions
                .iter()
                .all(|native_ref| native_ref == "sdk-session")
        );

        app.set_plan_mode(&session.id, true).unwrap();
        app.send_prompt(&session.id, "plan mode").unwrap();
        wait_until(|| {
            app.list_sessions()
                .iter()
                .any(|item| item.id == session.id && item.status == SessionStatus::Idle)
                && lock(&fake.state)
                    .configuration
                    .as_ref()
                    .is_some_and(|config| config.enabled.is_some())
        });
        {
            let state = lock(&fake.state);
            let config = state.configuration.as_ref().unwrap();
            assert!(config.disabled.contains(&"bash".to_string()));
            assert!(config.disabled.contains(&"replace".to_string()));
            assert!(
                config
                    .enabled
                    .as_ref()
                    .unwrap()
                    .contains(&"read".to_string())
            );
            assert!(state.effective_tools.contains(&"eht_plan".to_string()));
            for name in ["bash", "write", "replace", "edit", "apply_patch"] {
                assert!(!state.effective_tools.iter().any(|tool| tool == name));
            }
        }

        app.set_plan_mode(&session.id, false).unwrap();
        app.send_prompt(&session.id, "normal after plan").unwrap();
        wait_until(|| {
            app.list_sessions()[0].status == SessionStatus::Idle
                && lock(&fake.state)
                    .configuration
                    .as_ref()
                    .is_some_and(|config| config.enabled.is_none())
        });
        {
            let state = lock(&fake.state);
            let config = state.configuration.as_ref().unwrap();
            assert_eq!(config.disabled, ["schedule"]);
            for name in [
                "bash",
                "write",
                "replace",
                "eht_html",
                "eht_question",
                "eht_plan",
            ] {
                assert!(state.effective_tools.iter().any(|tool| tool == name));
            }
        }
        app.send_prompt(&session.id, "hold").unwrap();
        wait_until(|| {
            sink.payloads("stream")
                .iter()
                .any(|event| event["text"] == "waiting")
        });
        app.interrupt(&session.id).unwrap();
        wait_until(|| lock(&fake.state).cancel_count == 1);
        assert_eq!(app.list_sessions()[0].status, SessionStatus::Idle);
        sink.clear();
        app.send_prompt(&session.id, "after interrupt").unwrap();
        wait_until(|| {
            app.list_sessions()[0].status == SessionStatus::Idle
                && sink
                    .payloads("stream")
                    .iter()
                    .any(|event| event["text"] == "planned")
        });
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_gives_up_on_an_unanswered_cancel_request_after_the_bound() {
        let fake = FakeHarness::start();
        lock(&fake.state).ignore_cancel_reply = true;
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        app.send_prompt(&session.id, "hold").unwrap();
        wait_until(|| {
            sink.payloads("stream")
                .iter()
                .any(|event| event["text"] == "waiting")
        });

        let started = Instant::now();
        app.shutdown();
        let elapsed = started.elapsed();
        assert!(
            (QUIT_CANCEL_TIMEOUT..QUIT_CANCEL_TIMEOUT + Duration::from_secs(1)).contains(&elapsed),
            "{elapsed:?}"
        );
        assert_eq!(lock(&fake.state).cancel_count, 1);
        assert_eq!(app.list_sessions()[0].status, SessionStatus::Idle);
    }

    #[cfg(unix)]
    #[test]
    fn quitting_while_the_prompt_is_on_its_way_still_asks_the_daemon_to_stop() {
        let fake = FakeHarness::start();
        lock(&fake.state).stall_before_send = Some(Duration::from_millis(300));
        let sink = Arc::new(Recorder::default());
        let app = EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        );
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        // More than the socket buffers hold, so the write itself takes a while.
        app.send_prompt(&session.id, &"x".repeat(2 * 1024 * 1024))
            .unwrap();
        wait_until(|| !sink.payloads("runtime.info").is_empty());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(lock(&fake.state).sent_sessions.len(), 0);

        app.shutdown();
        assert_eq!(lock(&fake.state).cancel_count, 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_model_list_comes_from_the_routes_of_logged_in_providers() {
        let fake = crate::testharness::FakeHarness::start();
        let route = |model: &str, api_method: &str| jcode_sdk::api::ModelRouteInfo {
            model: model.into(),
            provider: "Anthropic".into(),
            api_method: api_method.into(),
            available: true,
            detail: String::new(),
            usage: None,
        };
        lock(&fake.state).routes = vec![
            route("gpt-4.1-mini", "claude-oauth"),
            route("claude-a", "claude-api"),
        ];
        let app = EhtApp::new_for_tests_with_client(Arc::new(Recorder::default()), fake.client());
        let dir = tempfile::tempdir().unwrap();
        let session = app.seed_session(dir.path(), "sdk-session", SessionStatus::Idle);
        let logins = [jcode::ProviderStatus {
            id: "anthropic-api".into(),
            display_name: "Anthropic API".into(),
            status: "not_configured".into(),
            available: false,
        }];

        let (models, _) = app.models_for(&session.id, &logins, None).unwrap();
        assert_eq!(
            models,
            [Choice {
                value: "claude-oauth:gpt-4.1-mini".into(),
                name: "gpt-4.1-mini".into(),
                provider: "Anthropic".into(),
                current: true,
            }]
        );
        lock(&fake.state).refuse_runtime_info = true;
        let error = app.models_for(&session.id, &logins, None).unwrap_err();
        assert!(
            error.to_string().contains("model catalog unavailable"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn profile_models_alone_make_a_model_list() {
        let (_fake, app, session, dir) = new_unprompted_session();
        let path = dir.path().join("jcode.toml");
        std::fs::write(&path, "[[providers.my-proxy.models]]\nid = \"qwen\"\n").unwrap();
        let (models, problem) = app.models_for(&session.id, &[], Some(&path)).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].value, "my-proxy:qwen");
        assert_eq!(problem, None);
        std::fs::write(&path, "broken =").unwrap();
        let error = app.models_for(&session.id, &[], Some(&path)).unwrap_err();
        assert!(error.to_string().contains("not valid"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn the_model_list_of_an_unprompted_session_survives_any_wait() {
        let (fake, app, session, _dir) = new_unprompted_session();
        lock(&fake.state).routes = vec![jcode_sdk::api::ModelRouteInfo {
            model: "claude-a".into(),
            provider: "Anthropic".into(),
            api_method: "claude-api".into(),
            available: true,
            detail: String::new(),
            usage: None,
        }];
        let count = || app.models_for(&session.id, &[], None).unwrap().0.len();
        assert_eq!(count(), 1);
        fake.restart_daemon();
        assert_eq!(count(), 1);
        send_and_settle(&fake, &app, &session.id);
    }

    /// `quickQuitTest` of `tests/formal/quit_ctrl_c.qnt`: the second Ctrl+C
    /// comes while the thread of the first one still interrupts.
    #[cfg(unix)]
    #[test]
    fn quitting_during_an_interrupt_leaves_no_turn_running() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        app.send_prompt(&session.id, "hold").unwrap();
        wait_until(|| {
            sink.payloads("stream")
                .iter()
                .any(|event| event["text"] == "waiting")
        });

        let (interrupted, id) = (Arc::clone(&app), session.id.clone());
        let interrupt = std::thread::spawn(move || interrupted.interrupt(&id));
        app.shutdown();
        assert_eq!(lock(&fake.state).cancel_count, 1);
        assert_eq!(app.list_sessions()[0].status, SessionStatus::Idle);
        let _ = interrupt.join();
    }

    #[cfg(unix)]
    #[test]
    fn no_turn_starts_after_quitting() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        );
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        app.shutdown();
        // A worker thread that lost the race with the quit.
        app.send_prompt(&session.id, "late").unwrap();
        assert!(lock(&app.inner.runs).is_empty());
        assert_eq!(app.list_sessions()[0].status, SessionStatus::Idle);
    }

    #[cfg(unix)]
    #[test]
    fn event_stream_ending_before_terminal_event_fails_the_turn() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.send_prompt(&session.id, "disconnect").unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Error);

        app.shutdown();
    }

    #[test]
    fn a_signed_out_user_is_sent_to_eht_login() {
        let views = provider_views(&[jcode::ProviderStatus {
            id: "openai".into(),
            display_name: "OpenAI".into(),
            status: "not_configured".into(),
            available: false,
        }]);
        let commands: Vec<&str> = views.iter().map(|v| v.login_command.as_str()).collect();
        assert_eq!(commands, ["eht login", "eht login openai"]);
    }

    #[cfg(unix)]
    #[test]
    fn selected_provider_id_matches_runtime_display_name() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app
            .inner
            .sessions
            .create(
                "anthropic-api",
                &Workspace {
                    path: workspace.path().to_path_buf(),
                },
                "sdk-session",
            )
            .unwrap();

        app.send_prompt(&session.id, "use selected provider")
            .unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);

        assert_eq!(lock(&fake.state).sent_sessions, ["sdk-session"]);
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_sdk_provider_binding_is_reported_before_the_turn_is_sent() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app
            .inner
            .sessions
            .create(
                "openai-api",
                &Workspace {
                    path: workspace.path().to_path_buf(),
                },
                "sdk-session",
            )
            .unwrap();

        app.send_prompt(&session.id, "do not send").unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Error);

        assert_eq!(lock(&fake.state).sent_sessions, Vec::<String>::new());
        app.shutdown();
    }

    #[test]
    fn question_round_trips_through_the_ui_answer() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        h.sink.clear();

        let asking = ask(&h.app, &session.id);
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
    fn question_continuation_preserves_modal_and_buffers_answer() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        let inner = Arc::clone(&h.app.inner);
        let first_session = session.id.clone();
        let first = std::thread::spawn(move || {
            inner.ask_question_with_timeout(
                &first_session,
                Question {
                    question: "ship it?".to_string(),
                    options: Some(vec!["yes".to_string(), "no".to_string()]),
                },
                Duration::from_millis(10),
            )
        });
        wait_until(|| !h.sink.payloads("tool.question").is_empty());
        let asked = h.sink.payloads("tool.question").remove(0);
        let request_id = asked["requestId"].as_str().unwrap().to_string();
        assert!(
            asked["browserUrl"]
                .as_str()
                .is_some_and(|url| url.starts_with("http://127.0.0.1:")),
            "{asked}"
        );

        assert!(first.join().unwrap().is_ok());
        assert_eq!(h.sink.payloads("tool.question").len(), 1);
        assert_eq!(
            h.app.list_sessions()[0].status,
            SessionStatus::WaitingForInput
        );
        let continuation = h.app.inner.ask_question_with_timeout(
            &session.id,
            Question {
                question: "ship it?".to_string(),
                options: Some(vec!["yes".to_string(), "no".to_string()]),
            },
            Duration::from_millis(10),
        );
        assert!(continuation.is_ok());
        assert_eq!(h.sink.payloads("tool.question").len(), 1);
        h.app.answer_question(&request_id, "yes").unwrap();

        let answer = h
            .app
            .inner
            .ask_question_with_timeout(
                &session.id,
                Question {
                    question: "ship it?".to_string(),
                    options: Some(vec!["yes".to_string(), "no".to_string()]),
                },
                Duration::from_millis(10),
            )
            .unwrap();
        assert_eq!(answer, "yes");
        assert_eq!(h.sink.payloads("tool.question").len(), 1);
        assert!(lock(&h.app.inner.pending).is_empty());
        let answered = h.sink.payloads("tool.question.answered");
        assert_eq!(answered.len(), 1, "{answered:?}");
        assert_eq!(answered[0]["requestId"].as_str().unwrap(), request_id);
    }

    #[cfg(unix)]
    #[test]
    fn skill_run_steps_until_done_and_records_patches() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.start_skill_run(&session.id, "build the thing").unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);

        // Two steps: the first reports continue, the driver clears and resends,
        // the second reports done and the run terminates.
        assert_eq!(lock(&fake.state).sent_sessions.len(), 2);
        let run = lock(&app.inner.skill_runs)
            .get(&session.id)
            .cloned()
            .unwrap();
        assert_eq!(*lock(&run.phase), crate::skill_state::RunPhase::Done);
        let state = run.store.state().unwrap();
        assert_eq!(state["decisions"], json!(["d1"]));
        assert_eq!(state["tests"]["status"], "passing");
        let dir = app
            .inner
            .state_dir(workspace.path())
            .join("state")
            .join(&session.id);
        let log = std::fs::read_to_string(dir.join("patches.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");
        assert!(!workspace.path().join(".eht").exists());
        // The skill.state event stream ends in done.
        let events = sink.payloads("skill.state");
        let phases: Vec<&str> = events.iter().filter_map(|p| p["phase"].as_str()).collect();
        assert_eq!(phases.last(), Some(&"done"), "{phases:?}");
        // The spec file matches its recorded hash.
        let body = std::fs::read(dir.join("skill.json")).unwrap();
        let recorded = std::fs::read_to_string(dir.join("skill.sha256")).unwrap();
        assert_eq!(
            recorded.trim(),
            <sha2::Sha256 as sha2::Digest>::digest(&body).iter().fold(
                String::new(),
                |mut out, b| {
                    use std::fmt::Write as _;
                    let _ = write!(out, "{b:02x}");
                    out
                }
            ),
        );
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn workflow_runs_end_to_end_after_approval() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.send_prompt(&session.id, "please run a workflow")
            .unwrap();
        // Approval question for the workflow appears; approve it.
        wait_until(|| !sink.payloads("tool.question").is_empty());
        let asked = sink.payloads("tool.question").remove(0);
        let request_id = asked["requestId"].as_str().unwrap().to_string();
        app.answer_question(&request_id, "Yes").unwrap();
        wait_until(|| {
            lock(&fake.state).tool_results.iter().any(|(_, output, _)| {
                output.contains("\"ok\":true") || output.contains("child report")
            })
        });
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        let results = lock(&fake.state).tool_results.clone();
        let wf_result = results
            .iter()
            .find(|(_, output, _)| output.contains("child report"))
            .unwrap_or_else(|| panic!("workflow tool result missing: {results:?}"));
        assert!(wf_result.1.contains("agents"), "{:?}", wf_result.1);
        app.shutdown();
    }

    #[test]
    fn workflow_snapshot_save_and_pause_controls() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let config_dir = tempfile::tempdir().unwrap();
        let mut app = EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        );
        Arc::get_mut(&mut app.inner).unwrap().config_dir = Some(config_dir.path().to_path_buf());
        let app = Arc::new(app);
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.send_prompt(&session.id, "please run a workflow")
            .unwrap();
        wait_until(|| !sink.payloads("tool.question").is_empty());
        let asked = sink.payloads("tool.question").remove(0);
        let request_id = asked["requestId"].as_str().unwrap().to_string();
        app.answer_question(&request_id, "Yes").unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        wait_until(|| !app.workflow_views().is_empty());

        // The snapshot records the finished run and its agent.
        let views = app.workflow_views();
        assert_eq!(views.len(), 1);
        let run = &views[0];
        assert_eq!(run.status, "done", "{:?}", run.outcome);
        assert!(!run.agents.is_empty(), "agents recorded in the view");
        assert!(run.agents.iter().all(|agent| agent.status == "done"));

        // `s` saves a loadable workflow file into the user config directory.
        let path = app.workflow_save(&run.id).unwrap();
        assert_eq!(path, config_dir.path().join("workflows/t.js"));
        assert!(!workspace.path().join(".eht").exists());
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            crate::workflow::validate_script(&saved).is_ok(),
            "the saved file must load as a workflow again: {saved}"
        );

        // `p` on a done run is an error; x/r on unknown ids error.
        assert!(app.workflow_toggle_pause(&run.id).is_err());
        assert!(app.workflow_stop_run("no-such-run").is_err());
        assert!(app.workflow_stop_agent(&run.id, 999).is_err());
        app.shutdown();
    }

    #[test]
    fn p_on_a_stopped_run_resumes_it_through_replay() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        // Seed a stopped run entry whose script re-runs one instant agent;
        // `p` must re-execute it on a fresh engine pass.
        let script =
            "export const meta = {\"name\":\"t\"}\nconst r = await agent('child task');\nreturn r;";
        let run = crate::workflow::WorkflowRun::new(
            "stopped-run".to_string(),
            "t".to_string(),
            script.to_string(),
            json!({}),
            workspace.path().to_path_buf(),
            session.id.clone(),
        );
        run.set_status(crate::workflow::WorkflowRunStatus::Stopped);
        lock(&app.inner.workflows).insert(run.id.clone(), Arc::clone(&run));

        assert_eq!(app.workflow_toggle_pause(&run.id).unwrap(), "running");
        wait_until(|| run.status() == crate::workflow::WorkflowRunStatus::Done);
        let view = run.view();
        assert!(
            view.outcome
                .as_deref()
                .unwrap_or("")
                .contains("child report"),
            "the resumed run must complete through the harness: {:?}",
            view.outcome
        );
        assert_eq!(
            view.agents.first().map(|agent| agent.status.as_str()),
            Some("done")
        );
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn pre_tool_gate_blocks_the_custom_tool_with_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join("gate.sh");
        std::fs::write(&hook, "#!/bin/sh\n[ \"$JCODE_HOOK_TOOL_NAME\" = eht_state_update ] || exit 0\necho hook-denied >&2\nexit 2\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
        std::fs::write(
            workspace.path().join(".eht/config.yaml"),
            format!("hooks:\n  pre_tool: {}\n", hook.display()),
        )
        .unwrap();
        crate::trust::trust_for_tests(workspace.path());
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.start_skill_run(&session.id, "gated work").unwrap();
        wait_until(|| {
            lock(&fake.state)
                .tool_results
                .iter()
                .any(|(_, _, err)| err.as_ref().is_some_and(|e| e.contains("hook-denied")))
        });
        let mut model = crate::tui::model::Model::new(
            "/workspace".into(),
            crate::types::VisibilitySettings::default(),
        );
        for (event, payload) in &*lock(&sink.events) {
            model.apply_event(event, payload);
        }
        let rows = screen_rows(&render_turn(&model, 100, 30));
        app.shutdown();
        assert!(
            rows.iter().any(|row| {
                row.trim_start().starts_with("✗ hook ") && row.contains("hook-denied")
            }),
            "missing hook denial in transcript:\n{}",
            rows.join("\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn post_tool_observer_fires_after_custom_tools() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("observed");
        let hook = dir.path().join("observer.sh");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\necho \"$JCODE_HOOK_EVENT:$JCODE_HOOK_TOOL_NAME\" >> {}\n",
                marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
        std::fs::write(
            workspace.path().join(".eht/config.yaml"),
            format!("hooks:\n  post_tool: {}\n", hook.display()),
        )
        .unwrap();
        crate::trust::trust_for_tests(workspace.path());
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.start_skill_run(&session.id, "observed work").unwrap();
        wait_until(|| lock(&fake.state).skill_prompts >= 2);
        wait_until(|| {
            std::fs::read_to_string(&marker)
                .is_ok_and(|text| text.contains("post_tool:eht_state_update"))
        });
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn jev_routing_picks_the_run_model() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 16384];
            let _ = stream.read(&mut buffer).unwrap();
            let body = r#"{"choices":[{"message":{"content":"{\"model\":\"strong-model:high\",\"reason\":\"hard\"}"}}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        // SAFETY: tests in this binary do not read these variables except the
        // routing path, which only this test configures.
        unsafe {
            std::env::set_var("OPENROUTER_API_KEY", "test-key");
            std::env::set_var("EHT_OPENROUTER_URL", format!("http://{address}"));
        }
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
        std::fs::write(
            workspace.path().join(".eht/config.yaml"),
            "routing:\n  candidates:\n    - cheap-model\n    - strong-model:high\n",
        )
        .unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.start_skill_run(&session.id, "a routing test").unwrap();
        wait_until(|| {
            lock(&fake.state)
                .models_set
                .iter()
                .any(|m| m == "strong-model")
        });
        wait_until(|| lock(&fake.state).skill_prompts >= 2);
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        let events = sink.payloads("routing");
        assert!(
            events
                .iter()
                .any(|payload| payload["model"] == "strong-model"),
            "the routing decision must be in the transcript: {events:?}"
        );
        assert_eq!(lock(&fake.state).message_efforts[0], "high");
        unsafe {
            std::env::remove_var("OPENROUTER_API_KEY");
            std::env::remove_var("EHT_OPENROUTER_URL");
        }
        server.join().unwrap();
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn advisor_runs_before_completion_without_blocking() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
        std::fs::write(
            workspace.path().join(".eht/config.yaml"),
            "models:\n  advisor: advisor-model\n",
        )
        .unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.start_skill_run(&session.id, "finish something")
            .unwrap();
        wait_until(|| lock(&fake.state).skill_prompts >= 2);
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        let opinions = sink.payloads("tool.advisor");
        assert!(
            opinions.iter().any(|payload| payload["opinion"]
                .as_str()
                .is_some_and(|text| text.contains("advisor says fine"))),
            "the advisor opinion must be in the transcript: {opinions:?}"
        );
        assert!(
            lock(&fake.state)
                .models_set
                .iter()
                .any(|m| m == "advisor-model"),
            "the advisor child must use the configured model"
        );
        let run = lock(&app.inner.skill_runs)
            .get(&session.id)
            .cloned()
            .unwrap();
        // The advisor never blocks: the run still completes.
        assert_eq!(*lock(&run.phase), crate::skill_state::RunPhase::Done);
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn subagent_returns_the_child_report() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.send_prompt(&session.id, "use a subagent").unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        let results = lock(&fake.state).tool_results.clone();
        assert!(
            results
                .iter()
                .any(|(_, output, _)| output.contains("child report")),
            "the child's report must reach the parent as the tool result: {results:?}"
        );
        assert!(
            !sink.payloads("tool.subagent").is_empty(),
            "the transcript must carry the subagent invocation"
        );
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn finish_gate_rejects_done_until_commands_pass() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
        std::fs::write(
            workspace.path().join(".eht/config.yaml"),
            "modes:\n  finish: ['sh gate.sh']\n",
        )
        .unwrap();
        // Fails the first invocation, passes every later one.
        std::fs::write(
            workspace.path().join("gate.sh"),
            "#!/bin/sh\nn=$(cat counter 2>/dev/null || echo 0)\necho $((n+1)) > counter\n[ \"$n\" -ge 1 ]\n",
        )
        .unwrap();
        crate::trust::trust_for_tests(workspace.path());
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.start_skill_run(&session.id, "finish something")
            .unwrap();
        // Step 2 reports done, the gate fails it once, and the retry at step 3
        // passes — the run completes only then.
        wait_until(|| lock(&fake.state).skill_prompts >= 3);
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        let run = lock(&app.inner.skill_runs)
            .get(&session.id)
            .cloned()
            .unwrap();
        assert_eq!(*lock(&run.phase), crate::skill_state::RunPhase::Done);
        let counter = std::fs::read_to_string(workspace.path().join("counter")).unwrap();
        assert_eq!(counter.trim(), "2", "gate must run exactly twice");
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn spec_approval_flows_through_the_question() {
        if !crate::spec_review::quint_tools_available() {
            eprintln!("pinned Quint tools not installed; skipping");
            return;
        }
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
        std::fs::write(
            workspace.path().join(".eht/config.yaml"),
            "modes:\n  quint: true\n",
        )
        .unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);

        app.send_prompt(&session.id, "write the spec first")
            .unwrap();
        wait_until(|| !sink.payloads("tool.spec").is_empty());
        wait_until(|| !sink.payloads("tool.question").is_empty());
        let asked = sink.payloads("tool.question").remove(0);
        let request_id = asked["requestId"].as_str().unwrap().to_string();
        assert!(
            asked["question"]
                .as_str()
                .unwrap()
                .contains("Approve this Quint specification"),
            "{asked}"
        );
        app.answer_question(&request_id, "Approve").unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        let spec_payloads = sink.payloads("tool.spec");
        assert!(
            spec_payloads[0]["log"]
                .as_str()
                .unwrap()
                .contains("passing"),
            "{spec_payloads:?}"
        );
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn plangoal_approval_starts_the_skill_run() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        app.set_model(&session.id, "saved-model").unwrap();
        app.set_plan_mode(&session.id, false).unwrap();
        app.set_mode(&session.id, "plangoal").unwrap();
        let footer = || {
            let mut model =
                crate::tui::model::Model::new("/w".into(), VisibilitySettings::default());
            for (event, payload) in &*lock(&sink.events) {
                model.apply_event(event, payload);
            }
            screen_rows(&render_turn(&model, 76, 24)).pop().unwrap()
        };

        app.send_prompt(&session.id, "build x").unwrap();
        // The planning turn carries the goal-setting preamble.
        wait_until(|| !sink.payloads("tool.question").is_empty());
        let waiting_footer = footer();
        assert!(
            waiting_footer.starts_with("gpt-4.1-mini"),
            "{waiting_footer}"
        );
        assert!(waiting_footer.contains(" · plan · "), "{waiting_footer}");
        assert!(
            !lock(&fake.state)
                .effective_tools
                .iter()
                .any(|tool| tool == "edit")
        );
        let asked = sink.payloads("tool.question").remove(0);
        let request_id = asked["requestId"].as_str().unwrap().to_string();
        // Picking the first option approves the plan.
        app.answer_question(&request_id, "a1").unwrap();
        // The approving turn ends, then the skill run drives itself to done.
        wait_until(|| lock(&fake.state).skill_prompts >= 2);
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        wait_until(|| {
            let idle_footer = footer();
            // The mode stays; the planning marker goes.
            idle_footer.starts_with("saved-model") && !idle_footer.contains(" · plan · ")
        });
        let run = lock(&app.inner.skill_runs)
            .get(&session.id)
            .cloned()
            .unwrap();
        assert_eq!(*lock(&run.phase), crate::skill_state::RunPhase::Done);
        assert_eq!(
            run.store.state().unwrap()["goal"].as_str().unwrap(),
            "Build X\n\nChosen direction: a1\n\n<p>plan</p>"
        );
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn resume_skill_run_reloads_state_and_continues() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        // Files survive from an earlier process: one applied patch is on disk.
        let store = crate::skill_state::SkillStore::activate(
            &app.inner.state_dir(workspace.path()),
            &session.id,
            &crate::skill_state::coding_spec(),
            &json!({"goal": "g"}),
        )
        .unwrap();
        store.apply(&json!({"decisions": ["kept"]})).unwrap();
        drop(store);

        app.resume_skill_run(&session.id).unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        // The fake drove the loop to completion: the run restarted stepping.
        assert!(lock(&fake.state).skill_prompts >= 1);
        // The audit log proves continuity: one pre-restart patch plus the two
        // step patches the fake applied after resuming.
        let log = std::fs::read_to_string(
            app.inner
                .state_dir(workspace.path())
                .join("state")
                .join(&session.id)
                .join("patches.jsonl"),
        )
        .unwrap();
        assert_eq!(log.lines().count(), 3, "{log}");
        assert!(log.contains("kept"), "{log}");
        app.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn interrupting_a_skill_run_marks_it_blocked_and_frees_the_session() {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let workspace = tempfile::tempdir().unwrap();
        let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        app.start_skill_run(&session.id, "goal").unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Running);
        app.interrupt(&session.id).unwrap();
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        let run = lock(&app.inner.skill_runs)
            .get(&session.id)
            .cloned()
            .unwrap();
        assert_eq!(*lock(&run.phase), crate::skill_state::RunPhase::Blocked);
        // The Session accepts user input again.
        assert!(app.send_prompt(&session.id, "hello").is_ok());
        wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
        app.shutdown();
    }

    #[test]
    fn user_prompts_are_rejected_while_a_skill_run_is_active() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Idle);
        let store = crate::skill_state::SkillStore::activate(
            h.workspace.path(),
            &session.id,
            &crate::skill_state::coding_spec(),
            &json!({"goal": "g"}),
        )
        .unwrap();
        lock(&h.app.inner.skill_runs).insert(
            session.id.clone(),
            Arc::new(crate::skill_state::RunState::new(store)),
        );
        assert!(h.app.send_prompt(&session.id, "hello").is_err());
        // A terminal run no longer blocks user input.
        let run = lock(&h.app.inner.skill_runs)
            .get(&session.id)
            .cloned()
            .unwrap();
        *lock(&run.phase) = crate::skill_state::RunPhase::Done;
        // The turn itself runs on a worker thread, so acceptance is enough.
        assert!(h.app.send_prompt(&session.id, "hello").is_ok());
    }

    #[test]
    fn interrupt_rejects_a_pending_question_and_removes_the_modal() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        let asking = ask(&h.app, &session.id);
        wait_until(|| !h.sink.payloads("tool.question").is_empty());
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
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        let asking = ask(&h.app, &session.id);
        wait_until(|| !lock(&h.app.inner.pending).is_empty());

        h.app.shutdown();

        let err = asking.join().unwrap().unwrap_err();
        assert!(
            err.contains("shutting down") || err.contains("stopped before"),
            "{err}"
        );
        assert!(lock(&h.app.inner.pending).is_empty());
    }

    const CANNOT_CLEAR: &str = "cannot clear a previously set reasoning-effort override";

    #[cfg(unix)]
    fn workspace_with(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".eht")).unwrap();
        std::fs::write(dir.path().join(".eht/config.yaml"), config).unwrap();
        dir
    }

    /// A new session on a fake runtime whose provider is `provider`.
    #[cfg(unix)]
    fn effort_session(
        provider: &str,
        config: &str,
    ) -> (FakeHarness, Arc<EhtApp>, SessionView, tempfile::TempDir) {
        let fake = FakeHarness::start();
        lock(&fake.state).runtime_provider = Some(provider.to_string());
        let dir = workspace_with(config);
        let app = app_on(&fake);
        let session = app
            .create_native_session(AUTO_PROVIDER, dir.path().to_str().unwrap())
            .unwrap();
        (fake, app, session, dir)
    }

    #[cfg(unix)]
    fn stored(app: &EhtApp, id: &str) -> Session {
        app.require_session(id).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn the_config_effort_applies_at_turn_start_without_becoming_a_choice() {
        let (fake, app, session, dir) =
            effort_session("Claude", "models:\n  reasoning_effort: high\n");
        assert_eq!(session.reasoning_effort, None);
        send_and_settle(&fake, &app, &session.id);
        assert_eq!(lock(&fake.state).efforts_set, ["high"]);
        assert!(stored(&app, &session.id).effort_sent);
        assert_eq!(stored(&app, &session.id).reasoning_effort, None);
        let view = app.list_sessions().remove(0);
        assert_eq!(view.config_effort, Some(ReasoningEffort::High));
        assert_eq!(view.mode.as_deref(), Some("interactive"));
        // The override is gone from the config: the next turn clears it.
        std::fs::remove_file(dir.path().join(".eht/config.yaml")).unwrap();
        send_and_settle(&fake, &app, &session.id);
        assert_eq!(lock(&fake.state).efforts_set, ["high", CLEAR_EFFORT]);
    }

    #[cfg(unix)]
    #[test]
    fn a_session_that_never_had_an_effort_is_sent_none() {
        let (fake, app, session, _dir) = effort_session("Claude", "");
        send_and_settle(&fake, &app, &session.id);
        assert_eq!(lock(&fake.state).efforts_set, Vec::<String>::new());
        assert!(!stored(&app, &session.id).effort_sent);
    }

    #[cfg(unix)]
    #[test]
    fn returning_to_the_default_clears_the_override_on_claude_and_openai() {
        for provider in ["Claude", "Anthropic API", "OpenAI"] {
            let (fake, app, session, _dir) = effort_session(provider, "");
            let id = session.id.as_str();
            app.set_run_options(id, false, Some(ReasoningEffort::High))
                .unwrap();
            send_and_settle(&fake, &app, id);
            assert_eq!(app.cycle_effort(id).unwrap(), None, "{provider}");
            send_and_settle(&fake, &app, id);
            assert_eq!(
                lock(&fake.state).efforts_set,
                ["high", CLEAR_EFFORT],
                "{provider}"
            );
            assert!(!stored(&app, id).effort_sent);
            send_and_settle(&fake, &app, id);
            assert_eq!(
                lock(&fake.state).efforts_set,
                ["high", CLEAR_EFFORT],
                "{provider}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn another_provider_keeps_the_effort_unless_the_config_has_a_default() {
        for provider in ["Gemini", "OpenAI-compatible", "openrouter"] {
            let (fake, app, session, dir) = effort_session(provider, "");
            let id = session.id.as_str();
            app.set_run_options(id, false, Some(ReasoningEffort::High))
                .unwrap();
            // Nothing was sent yet, so there is nothing to clear.
            assert_eq!(app.cycle_effort(id).unwrap(), None);
            app.set_run_options(id, false, Some(ReasoningEffort::High))
                .unwrap();
            send_and_settle(&fake, &app, id);
            let error = app.cycle_effort(id).unwrap_err().to_string();
            assert!(error.contains(CANNOT_CLEAR), "{error}");
            assert_eq!(
                stored(&app, id).reasoning_effort,
                Some(ReasoningEffort::High)
            );
            std::fs::write(
                dir.path().join(".eht/config.yaml"),
                "models:\n  reasoning_effort: low\n",
            )
            .unwrap();
            assert_eq!(app.cycle_effort(id).unwrap(), None);
            send_and_settle(&fake, &app, id);
            assert_eq!(lock(&fake.state).efforts_set, ["high", "low"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn clearing_never_fails_a_turn() {
        // The provider changes after the default was chosen, or jcode refuses.
        for (provider, refuse) in [("Gemini", false), ("Claude", true)] {
            let (fake, app, session, _dir) = effort_session("Claude", "");
            let id = session.id.as_str();
            app.set_run_options(id, false, Some(ReasoningEffort::High))
                .unwrap();
            send_and_settle(&fake, &app, id);
            assert_eq!(app.cycle_effort(id).unwrap(), None);
            {
                let mut state = lock(&fake.state);
                state.runtime_provider = Some(provider.to_string());
                state.refuse_effort_clear = refuse;
            }
            send_and_settle(&fake, &app, id);
            assert_eq!(lock(&fake.state).efforts_set, ["high"]);
            assert!(stored(&app, id).effort_sent);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_model_change_makes_the_provider_unknown() {
        let (fake, app, session, _dir) = effort_session("Claude", "");
        let id = session.id.as_str();
        app.set_run_options(id, false, Some(ReasoningEffort::High))
            .unwrap();
        send_and_settle(&fake, &app, id);
        app.set_model(id, "another-model").unwrap();
        let error = app.cycle_effort(id).unwrap_err().to_string();
        assert!(error.contains(CANNOT_CLEAR), "{error}");
        // Reopening the Session asks the runtime again.
        app.resume_session(id).unwrap();
        assert_eq!(app.cycle_effort(id).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_effort_steps_through_the_ring_also_during_a_turn() {
        use ReasoningEffort::{High, Low, Max, Medium, Minimal, None as Off, Xhigh};
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        let step = || h.app.cycle_effort(&session.id).unwrap();
        assert_eq!(
            [step(), step(), step(), step(), step()],
            [Some(Low), Some(Medium), Some(High), None, Some(Low)]
        );
        for outside in [Off, Minimal, Xhigh, Max] {
            h.app
                .set_run_options(&session.id, false, Some(outside))
                .unwrap();
            assert_eq!(step(), None, "{outside:?}");
        }
    }

    #[test]
    fn the_mode_switches_back_and_forth_and_says_why_it_cannot() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
        assert_eq!(h.app.cycle_mode(&session.id).unwrap(), "plangoal");
        assert_eq!(h.app.list_sessions()[0].mode.as_deref(), Some("plangoal"));
        assert_eq!(h.app.cycle_mode(&session.id).unwrap(), "interactive");
        assert!(h.app.cycle_mode("nope").is_err());

        std::fs::create_dir(h.workspace.path().join(".eht")).unwrap();
        std::fs::write(h.workspace.path().join(".eht/config.yaml"), "modes: 1\n").unwrap();
        let other = h
            .app
            .seed_session(h.workspace.path(), "jc-2", SessionStatus::Idle);
        let error = h.app.cycle_mode(&other.id).unwrap_err().to_string();
        assert!(!error.contains('\n'), "{error}");
        assert_eq!(h.app.list_sessions()[1].mode, None);
    }

    #[test]
    fn fast_mode_is_rejected_instead_of_silently_ignored() {
        let h = harness();
        let session = h
            .app
            .seed_session(h.workspace.path(), "jc-1", SessionStatus::Idle);

        assert!(
            h.app
                .set_run_options(&session.id, true, Some(ReasoningEffort::High))
                .is_err()
        );

        let unchanged = h.app.list_sessions().remove(0);
        assert!(!unchanged.fast_mode);
        assert_eq!(unchanged.reasoning_effort, None);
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
