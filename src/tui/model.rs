//! Terminal UI state: folds `EhtApp` push events and key presses into what the
//! view draws, and turns user intent into [`Action`]s the run loop executes.
//!
//! Pure: no terminal and no jcode, so every rule here is unit-testable.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::Value;

use super::choices::{ChoiceList, ListKind, SHOW_CATEGORIES};
use super::composer::{Composer, Query};
use super::files::FileIndex;

pub(crate) mod login;
pub(crate) mod mcp;
pub(crate) mod mcp_add;
mod monitor;
pub(crate) mod skills;
use crate::app::SessionView;
use crate::event::{TokenUsage, ToolBlock, ToolState};
use crate::models::Choice;
use crate::types::{
    AUTO_PROVIDER, ReasoningEffort, SessionStatus, VisibilityCategory, VisibilityMode,
    VisibilitySettings,
};
pub use login::AuthAction;
pub use mcp::McpAction;

/// Transcript bytes kept per Session; older entries are dropped first so a
/// long-running Session cannot grow the process without bound.
pub(crate) const MAX_TRANSCRIPT_BYTES: usize = 1024 * 1024;

/// How long a first Ctrl+C waits for the second one that quits.
const QUIT_WINDOW: Duration = Duration::from_secs(2);

/// Something the run loop must ask `EhtApp` to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// `/monitor stop`: one monitor, or all of them.
    MonitorStop(Option<String>),
    OpenWorkspace(String),
    CreateSession {
        provider: String,
        workspace: String,
    },
    ResumeSession(String),
    Send {
        session_id: String,
        /// Names the input in the `input.*` events.
        input_id: String,
        text: String,
    },
    Interrupt(String),
    /// Load the `/model` list; the reply carries `request` back.
    ListModels {
        session_id: String,
        request: u64,
    },
    SetPlanMode {
        session_id: String,
        active: bool,
    },
    SetModel {
        session_id: String,
        model: String,
    },
    SetEffort {
        session_id: String,
        effort: ReasoningEffort,
    },
    /// Tab: the other mode.
    CycleMode(String),
    /// Shift+Tab: the next step of the effort ring.
    CycleEffort(String),
    SetVisibility(VisibilityCategory, VisibilityMode),
    Answer {
        request_id: String,
        answer: String,
    },
    /// Open the focused Session's latest card in terminal-browser.
    Browse(String),
    SetMode {
        session_id: String,
        mode: String,
    },
    /// `p` in the workflows panel: pause, resume, or re-run the run.
    WorkflowPause(String),
    /// `x` with run focus: stop the whole run.
    WorkflowStopRun(String),
    /// `x` with agent focus: stop that agent.
    WorkflowStopAgent(String, usize),
    /// `r`: restart the selected agent.
    WorkflowRestartAgent(String, usize),
    /// `s`: save the run's script as a named workflow file.
    WorkflowSave(String),
    /// Read the Session's skills; the reply carries `request` back. `show`
    /// is `/skills`, which also prints them.
    ListSkills {
        session_id: String,
        request: u64,
        show: bool,
    },
    /// `/login`, `/logout` and `/auth`; runs on the login workers.
    Auth(AuthAction),
    Mcp(McpAction),
    /// Read the budgets of a new `/loop`; the reply carries `request` back.
    LoopBudgets {
        session_id: String,
        request: u64,
    },
}

/// What one transcript entry holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A prompt the user sent.
    Prompt,
    /// Streamed agent output, subject to the Visibility Mode of its category.
    Output(VisibilityCategory),
    /// A plan card or grid rendered as text.
    Card,
    Tool,
    Failure,
    /// A warning that is not a failure of the turn, such as a model switch.
    Notice,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: EntryKind,
    pub text: String,
    pub(crate) tool: Option<ToolBlock>,
}

/// An accepted input the model has not received yet, shown after the
/// transcript until `input.delivered` or `input.returned` settles it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingInput {
    pub id: String,
    pub session_id: String,
    pub text: String,
    /// Entered while a turn was running, so it waits for that turn.
    pub queued: bool,
}

/// Drill level of the `/workflows` panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WfLevel {
    /// The run list.
    #[default]
    Runs,
    /// Phases of the selected run, with agent counts.
    Phases,
    /// Agents of the selected phase.
    Agents,
    /// One agent's detail.
    Detail,
}

/// State of the `/workflows` panel: selections survive snapshot refreshes
/// because they index into the latest snapshot each time.
#[derive(Debug, Default)]
pub struct WorkflowsPanel {
    /// Whether the panel is open and capturing keys.
    pub open: bool,
    /// Latest snapshot, refreshed by the run loop.
    pub runs: Vec<crate::workflow::WorkflowRunView>,
    /// Selected run index.
    pub run: usize,
    /// Selected phase index within the run's phase list.
    pub phase: usize,
    /// Selected agent index within the filtered agents of the phase.
    pub agent: usize,
    /// Drill level.
    pub level: WfLevel,
    /// Status filter cycle: 0 = all, then running/queued/done/failed/stopped.
    pub filter: usize,
    /// Detail scroll in lines.
    pub detail_scroll: u16,
    /// Whether the detail shows prompt and result in full.
    pub detail_expanded: bool,
}

/// The synthetic phase grouping agents dispatched outside any `phase()` call.
pub const WF_NO_PHASE: &str = "(no phase)";

const STATUSES: [&str; 5] = ["running", "queued", "done", "failed", "stopped"];

impl WorkflowsPanel {
    /// The selected run, if any.
    #[must_use]
    pub fn current_run(&self) -> Option<&crate::workflow::WorkflowRunView> {
        self.runs.get(self.run)
    }

    /// Phase titles of the selected run, with the synthetic group last when
    /// any agent lacks a phase.
    #[must_use]
    pub fn phases(&self) -> Vec<String> {
        let Some(run) = self.current_run() else {
            return Vec::new();
        };
        let mut titles = run.phases.clone();
        if run.agents.iter().any(|agent| agent.phase.is_none()) {
            titles.push(WF_NO_PHASE.to_string());
        }
        if titles.is_empty() && !run.agents.is_empty() {
            titles.push(WF_NO_PHASE.to_string());
        }
        titles
    }

    /// Agents of the selected phase after the status filter.
    #[must_use]
    pub fn agents(&self) -> Vec<&crate::workflow::WorkflowAgentView> {
        let Some(run) = self.current_run() else {
            return Vec::new();
        };
        let phases = self.phases();
        let Some(phase) = phases.get(self.phase) else {
            return Vec::new();
        };
        let in_phase: Vec<_> = run
            .agents
            .iter()
            .filter(|agent| {
                let title = agent.phase.as_deref().unwrap_or(WF_NO_PHASE);
                title == phase
            })
            .collect();
        match STATUSES.get(self.filter.saturating_sub(1)) {
            Some(status) if self.filter > 0 => in_phase
                .into_iter()
                .filter(|agent| agent.status == *status)
                .collect(),
            _ => in_phase,
        }
    }
}

/// An open `eht_question` or permission request.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionView {
    pub request_id: String,
    pub session_ref: String,
    pub question: String,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    /// Loopback question page for terminal-browser; absent without the server.
    #[serde(default)]
    pub browser_url: Option<String>,
    /// A permission request takes one of its options, never typed text.
    #[serde(default)]
    pub permission: bool,
}

/// Keyboard focus: which surface keys go to. Tab cycles through the open
/// surfaces, so a modal never blocks the rest of the UI (owner e11211).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Focus {
    /// The prompt input line.
    #[default]
    Input,
    /// The `/workflows` pane.
    Workflows,
    /// The question pane.
    Question,
    /// The list of a command's arguments.
    Choices,
    /// The open `/login` or `/logout`.
    Login,
    /// The steps of a bare `/mcp add`.
    McpAdd,
}

#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct RuntimeView {
    pub provider: Option<String>,
    pub model: Option<String>,
    #[serde(rename = "planMode")]
    pub plan_mode: Option<bool>,
    pub effort: Option<String>,
    /// Said beside the model in the footer.
    pub note: Option<String>,
}

#[derive(Debug, Default)]
pub struct Model {
    pub workspace: String,
    /// The home directory, by every name it has; shown as `~`.
    pub(crate) home: Vec<PathBuf>,
    /// Id of the Session this process resumed at startup.
    pub(crate) resumed: Option<String>,
    pub sessions: Vec<SessionView>,
    /// Index into `sessions` of the focused Session.
    pub selected: usize,
    /// Keyed by the Session's native ref, which is what stream events carry.
    transcripts: HashMap<String, Vec<Entry>>,
    /// Accepted inputs the model has not received, oldest first.
    pending: Vec<PendingInput>,
    runtime: HashMap<String, RuntimeView>,
    turn_runtime: HashSet<String>,
    usage: HashMap<String, TokenUsage>,
    turn_starts: HashMap<String, Instant>,
    skill_steps: HashMap<String, u64>,
    line_counts: RefCell<HashMap<u16, u16>>,
    pub(crate) revision: u64,
    /// Open questions, oldest first; the first one is shown.
    pub questions: Vec<QuestionView>,
    /// Highlighted option of the shown question.
    pub option_cursor: usize,
    pub(crate) question_scroll: Option<u16>,
    pub(crate) question_viewport: Cell<(u16, u16, u16)>,
    pub(crate) question_answer: Composer,
    /// Session ids with Plan Mode on.
    plan_modes: HashMap<String, bool>,
    /// Latest terminal-browser card URL per Session native ref.
    card_urls: HashMap<String, String>,
    pub input: Composer,
    /// Paths offered after `@`.
    pub(crate) files: FileIndex,
    /// Text the run loop must hand to the terminal's clipboard.
    pub(crate) clipboard: Option<String>,
    /// What `clipboard` holds, when it is not the latest response.
    pub(crate) clipboard_label: Option<&'static str>,
    pub notice: Option<String>,
    /// Said once the first Session is selected.
    pub(crate) startup_line: Option<String>,
    pub visibility: VisibilitySettings,
    /// Shows folded Rolling output in full.
    pub expanded: bool,
    /// First transcript row on show, which new output does not move; `None`
    /// follows the tail.
    pub scroll: Option<u16>,
    /// First row of the transcript's tail, as last drawn.
    pub(crate) transcript_tail: Cell<u16>,
    /// Session id to focus once the `sessions` event lists it.
    pending_select: Option<String>,
    /// The `/workflows` panel.
    pub workflows: WorkflowsPanel,
    /// Which surface keys go to.
    pub focus: Focus,
    /// The open list of a command's arguments.
    pub(crate) choices: Option<ChoiceList>,
    /// Model ids by the `/model` argument that reaches them, from the lists
    /// loaded so far; a profile the user named is not otherwise recognised.
    shown_names: HashMap<String, String>,
    /// The skills of the Session they were last asked for.
    skills: skills::Cache,
    /// Numbers the `/model` loads and the logins, to drop a reply nothing
    /// waits for.
    last_request: u64,
    /// The open `/login` or `/logout`.
    pub(crate) login: Option<login::Panel>,
    /// The login or logout whose worker is still running.
    auth_running: Option<u64>,
    /// What `/mcp` last read.
    mcp: mcp::State,
    /// The open steps of a bare `/mcp add`.
    pub(crate) mcp_add: Option<mcp_add::Wizard>,
    /// The `/loop` of this process.
    pub(crate) looping: crate::loop_run::LoopState,
    /// The monitors, as the run loop last read them.
    pub(crate) monitors: Vec<crate::monitor::View>,
    /// Inputs that are notifications of monitors, not the user's.
    monitor_inputs: HashSet<String>,
    /// Set by Ctrl+C: another one before this instant quits.
    pub(crate) quit_armed: Option<Instant>,
    pub quit: bool,
}

/// One line of the list above the composer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Suggestion<'a> {
    /// What Tab puts before `word`: `/`, `@` or, for an argument, nothing.
    pub prefix: &'static str,
    pub word: &'a str,
    /// Arguments the command takes.
    pub arguments: &'a str,
    pub description: &'a str,
    /// Where a skill comes from; `None` for a command or a path.
    pub scope: Option<&'static str>,
}

/// Commands offered after `/`: name, arguments, description.
const COMMANDS: [(&str, &str, &str); 20] = [
    ("auth", "", "show the login status"),
    ("browse", "", "open the latest card in terminal-browser"),
    ("copy", "", "copy the latest response"),
    ("effort", "[level]", "set the reasoning effort"),
    ("help", "", "list commands and keys"),
    ("login", "[provider]", "sign in to a provider"),
    ("logout", "[provider]", "remove a provider's login"),
    (
        "loop",
        "<Nm|Nh> <instruction>|status|stop",
        "repeat an instruction at an interval",
    ),
    (
        "mcp",
        "[list|test|login|logout|add|remove|enable|disable]",
        "browse and configure MCP servers",
    ),
    ("mode", "[interactive|plangoal]", "set the session mode"),
    ("model", "[id]", "set the model"),
    ("monitor", "[stop <id>|stop all]", "list and stop monitors"),
    ("new", "[provider]", "start a new session"),
    ("open", "<dir>", "change the workspace"),
    ("plan", "[on|off]", "turn Plan mode on or off"),
    ("quit", "", "quit eht"),
    ("resume", "", "reconnect the current session"),
    (
        "show",
        "[tool|output|thought <mode>]",
        "set what the transcript shows",
    ),
    ("skills", "", "list skills and where they load from"),
    ("workflows", "", "show workflow runs"),
];

const HELP: &str = "/new [provider]  /open <dir>  /workflows  /browse  /copy  /skills  /mcp [list|test|login|logout|add|remove|enable|disable <name>]  /<skill> [args]  /loop <Nm|Nh> <instruction>  /loop status|stop  /monitor [stop <id>|stop all]  /model [id]  /effort [level]  /mode [interactive|plangoal]  /plan [on|off]  /login [provider]  /logout [provider]  /auth  /show [tool|output|thought hidden|rolling|full]  /quit · a command without its argument opens a list · Enter: send · Ctrl-J: newline · Up/Down: history · Tab: complete / or @, move focus while a panel, list or question is open, else switch mode · Shift-Tab: move focus back, else reasoning effort (default, low, medium, high) · Esc: interrupt · Ctrl-C: interrupt or clear, twice to quit · Ctrl-E: expand · wheel/PgUp/PgDn: scroll · End: latest · Ctrl-D: quit · ? in an empty message: this help";

impl Model {
    #[must_use]
    pub fn new(workspace: String, visibility: VisibilitySettings) -> Self {
        Self {
            workspace,
            visibility,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn current(&self) -> Option<&SessionView> {
        self.sessions.get(self.selected)
    }

    #[must_use]
    pub fn transcript(&self, native_ref: &str) -> &[Entry] {
        self.transcripts.get(native_ref).map_or(&[], Vec::as_slice)
    }

    /// The current Session's inputs that the model has not received yet.
    pub(crate) fn pending(&self) -> impl Iterator<Item = &PendingInput> {
        let session = self.current().map_or("", |session| session.id.as_str());
        self.pending
            .iter()
            .filter(move |input| input.session_id == session)
    }

    #[cfg(test)]
    pub(crate) fn deliver_pending(&mut self) {
        let ids: Vec<_> = self.pending.iter().map(|input| &input.id).collect();
        let payload = serde_json::json!({"ids": ids});
        self.apply_event("input.delivered", &payload);
    }

    /// Remove the inputs an `input.*` event names; oldest first.
    fn settle_pending(&mut self, payload: &Value) -> Vec<PendingInput> {
        let ids = Vec::<String>::deserialize(&payload["ids"]).unwrap_or_default();
        let settled: Vec<_> = self
            .pending
            .extract_if(.., |input| ids.contains(&input.id))
            .collect();
        if !settled.is_empty() {
            self.invalidate_transcript();
        }
        settled
    }

    /// The workspace path, with `~` for the home directory.
    pub(crate) fn workspace_label(&self) -> Cow<'_, str> {
        let path = Path::new(&self.workspace);
        match self
            .home
            .iter()
            .find_map(|home| path.strip_prefix(home).ok())
        {
            None => Cow::Borrowed(&self.workspace),
            Some(rest) if rest.as_os_str().is_empty() => Cow::Borrowed("~"),
            Some(rest) => Cow::Owned(format!("~/{}", rest.display())),
        }
    }

    /// Whether the shown Session was resumed at startup.
    pub(crate) fn is_resumed(&self) -> bool {
        self.resumed
            .as_ref()
            .is_some_and(|id| self.current().is_none_or(|session| session.id == *id))
    }

    /// The name to show for a `/model` argument.
    pub(crate) fn model_name<'a>(&'a self, spec: &'a str) -> &'a str {
        self.shown_names
            .get(spec)
            .map_or_else(|| crate::models::model_name(spec), String::as_str)
    }

    pub(crate) fn runtime(&self) -> Option<&RuntimeView> {
        self.runtime.get(&self.current()?.native_ref)
    }

    pub(crate) fn current_turn_runtime(&self) -> Option<&RuntimeView> {
        let session = self.current()?;
        self.turn_runtime
            .contains(&session.native_ref)
            .then(|| self.runtime())
            .flatten()
    }

    pub(crate) fn remaining_context(&self) -> Option<u128> {
        let usage = self.usage.get(&self.current()?.native_ref)?;
        let budget = usage.effective_budget? as u128;
        if budget == 0 {
            return None;
        }
        let session_ref = &self.current()?.native_ref;
        let provider = self.runtime()?.provider.as_deref()?.to_ascii_lowercase();
        let input = u128::from(usage.input);
        let used = if self.separate_cache(session_ref) {
            input
                + u128::from(usage.cache_read_input.unwrap_or(0))
                + u128::from(usage.cache_creation_input.unwrap_or(0))
        } else if matches!(provider.as_str(), "openai" | "openai api" | "openai-api") {
            input
        } else {
            return None;
        };
        Some(budget.saturating_sub(used) * 100 / budget)
    }

    /// Whether the Provider counts cached prompt tokens beside the input.
    pub(crate) fn separate_cache(&self, session_ref: &str) -> bool {
        self.runtime
            .get(session_ref)
            .and_then(|runtime| runtime.provider.as_deref())
            .is_some_and(crate::loop_run::separate_cache)
    }

    pub(crate) fn in_skill_run(&self, session_ref: &str) -> bool {
        self.skill_steps.contains_key(session_ref)
    }

    pub(crate) fn has_pending_input(&self, id: &str) -> bool {
        self.pending.iter().any(|input| input.id == id)
    }

    pub(crate) fn is_command(name: &str) -> bool {
        login::is_command(name) || name == "q" || COMMANDS.iter().any(|(word, ..)| *word == name)
    }

    pub(crate) fn working(&self) -> Option<(Duration, Option<u64>)> {
        let session = self.current()?;
        if session.status != SessionStatus::Running {
            return None;
        }
        Some((
            self.turn_starts.get(&session.id)?.elapsed(),
            self.skill_steps.get(&session.native_ref).copied(),
        ))
    }

    /// Whether `?` opens the help. Everywhere else it is text.
    pub(crate) fn can_open_help(&self) -> bool {
        let elsewhere = match self.focus {
            Focus::Input => false,
            Focus::Question => !self.questions.is_empty(),
            Focus::Workflows => self.workflows.open,
            Focus::Choices => self.choices.is_some(),
            Focus::Login => self.login.is_some(),
            Focus::McpAdd => self.mcp_add.is_some(),
        };
        !elsewhere && self.input.is_empty()
    }

    /// Whether the transcript ends with a failed turn and Up recalls the
    /// message that started it.
    pub(crate) fn can_retry(&self) -> bool {
        let Some(session) = self.current() else {
            return false;
        };
        let transcript = self.transcript(&session.native_ref);
        let last = transcript
            .iter()
            .rfind(|entry| entry.kind == EntryKind::Prompt);
        let failed = transcript
            .last()
            .is_some_and(|entry| entry.kind == EntryKind::Failure);
        failed
            && session.status == SessionStatus::Error
            && self.focus == Focus::Input
            && self.input.is_empty()
            && last.is_some_and(|entry| self.input.last_entry() == Some(&entry.text))
    }

    pub(crate) fn line_count(&self, width: u16, measure: impl FnOnce() -> u16) -> u16 {
        *self
            .line_counts
            .borrow_mut()
            .entry(width)
            .or_insert_with(measure)
    }

    #[must_use]
    pub fn plan_mode(&self, session_id: &str) -> bool {
        self.plan_modes.get(session_id).copied().unwrap_or(false)
    }

    /// Focus `session_id` now if listed, else once a `sessions` event lists it.
    pub fn select(&mut self, session_id: &str) {
        match self.sessions.iter().position(|s| s.id == session_id) {
            Some(index) => {
                if self.selected != index || self.scroll.is_some() {
                    self.selected = index;
                    self.scroll = None;
                    self.invalidate_transcript();
                }
            }
            None => self.pending_select = Some(session_id.to_string()),
        }
        self.close_foreign_list();
    }

    /// Replace a changed workflow snapshot, clamping selections into range.
    pub fn set_workflow_runs(&mut self, runs: Vec<crate::workflow::WorkflowRunView>) {
        if self.workflows.runs == runs {
            return;
        }
        self.revision += 1;
        self.workflows.runs = runs;
        let panel = &mut self.workflows;
        if panel.run >= panel.runs.len() {
            panel.run = panel.runs.len().saturating_sub(1);
        }
        let phase_count = panel.phases().len();
        if panel.phase >= phase_count {
            panel.phase = phase_count.saturating_sub(1);
        }
        let agent_count = panel.agents().len();
        if panel.agent >= agent_count {
            panel.agent = agent_count.saturating_sub(1);
        }
    }

    pub(crate) fn active_workflow_run(&self) -> Option<&crate::workflow::WorkflowRunView> {
        self.workflows
            .runs
            .iter()
            .find(|run| run.status == "running" || run.status == "paused")
    }

    pub(crate) fn watching_workflows(&self) -> bool {
        self.workflows.open || self.active_workflow_run().is_some()
    }

    /// One-line progress for the footer, while any run is active.
    #[must_use]
    pub fn workflow_progress(&self) -> Option<(String, &str)> {
        let run = self.active_workflow_run()?;
        let total = run.agents.len();
        let done = run
            .agents
            .iter()
            .filter(|agent| agent.status == "done")
            .count();
        Some((format!("{} · {done}/{total} agents", run.status), &run.name))
    }

    fn invalidate_transcript(&mut self) {
        self.revision += 1;
        self.line_counts.get_mut().clear();
    }

    /// Fold one `EhtApp` push event. Malformed payloads are ignored.
    #[allow(clippy::too_many_lines)]
    pub fn apply_event(&mut self, event: &str, payload: &Value) {
        match event {
            "sessions" => self.apply_sessions(payload),
            "stream" => self.apply_stream(payload),
            "runtime.info" => {
                if let (Some(session_ref), Ok(runtime)) = (
                    payload["sessionRef"].as_str(),
                    RuntimeView::deserialize(payload),
                ) {
                    let active = self.sessions.iter().any(|session| {
                        session.native_ref == session_ref
                            && self.turn_starts.contains_key(&session.id)
                    });
                    let first_report = active && self.turn_runtime.insert(session_ref.to_string());
                    let previous = self.runtime.get(session_ref);
                    if !first_report && previous == Some(&runtime) {
                        return;
                    }
                    self.revision += 1;
                    if previous.is_none_or(|previous| {
                        previous.provider != runtime.provider || previous.model != runtime.model
                    }) {
                        self.usage.remove(session_ref);
                    }
                    self.runtime.insert(session_ref.to_string(), runtime);
                }
            }
            "history" => self.restore_transcript(payload),
            "input.delivered" => {
                for input in self.settle_pending(payload) {
                    let kind = if self.monitor_inputs.remove(&input.id) {
                        EntryKind::Card
                    } else {
                        EntryKind::Prompt
                    };
                    let session = self.sessions.iter().find(|s| s.id == input.session_id);
                    if let Some(native_ref) = session.map(|s| s.native_ref.clone()) {
                        self.push(&native_ref, kind, &input.text);
                    }
                }
            }
            "input.returned" => {
                let mut returned = self.settle_pending(payload);
                returned.retain(|input| !self.loop_input_returned(&input.id));
                // Nor is the output of a command the user's draft.
                returned.retain(|input| !self.monitor_inputs.remove(&input.id));
                let texts: Vec<_> = returned.iter().map(|input| input.text.as_str()).collect();
                self.input.put_back(&texts.join("\n"));
            }
            "tool.hook" => {
                if let (Some(session_ref), Some(name), Some(reason)) = (
                    payload["sessionRef"].as_str(),
                    payload["name"].as_str(),
                    payload["reason"].as_str(),
                ) {
                    self.push(
                        session_ref,
                        EntryKind::Failure,
                        &format!("hook {name}: {reason}"),
                    );
                }
            }
            "tool.advisor" => {
                let Some(session_ref) = payload["sessionRef"]
                    .as_str()
                    .or_else(|| self.current().map(|s| s.native_ref.as_str()))
                    .map(str::to_string)
                else {
                    return;
                };
                if let Some(opinion) = payload["opinion"].as_str() {
                    let mut advisor = ToolBlock::new(String::new(), "advisor".into());
                    advisor.append_output(opinion);
                    advisor.finish(None);
                    self.update_tool(&session_ref, advisor);
                }
            }
            "tool.question" => {
                if let Ok(question) = QuestionView::deserialize(payload)
                    && !self
                        .questions
                        .iter()
                        .any(|q| q.request_id == question.request_id)
                {
                    // The next key of someone who is typing must not grant
                    // a permission.
                    // An open list keeps the keys, so that its Enter cannot
                    // answer.
                    // Nor may a key being typed for a login.
                    if self.choices.is_none()
                        && self.login.is_none()
                        && self.mcp_add.is_none()
                        && (!question.permission || self.input.is_empty())
                    {
                        self.focus = Focus::Question;
                    }
                    self.questions.push(question);
                    self.revision += 1;
                }
            }
            "tool.question.cancelled" | "tool.question.answered" => {
                if let Some(id) = payload.get("requestId").and_then(Value::as_str) {
                    self.remove_question(id);
                }
            }
            "tool.plan" => {
                let Some(session_ref) = payload.get("sessionRef").and_then(Value::as_str) else {
                    return;
                };
                self.record_card_url(session_ref, payload);
                let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
                let choice = payload.get("choice").and_then(Value::as_u64).unwrap_or(0);
                let mut text = format!(
                    "Plan: {title}\n{}",
                    html_to_text(payload.get("html").and_then(Value::as_str).unwrap_or(""),)
                );
                if let Some(options) = payload.get("options").and_then(Value::as_array) {
                    for (i, option) in options.iter().enumerate() {
                        let mark = if (i as u64) + 1 == choice { '>' } else { ' ' };
                        let _ = write!(
                            text,
                            "\n{mark} {}. {}",
                            i + 1,
                            option.as_str().unwrap_or("")
                        );
                    }
                }
                self.push(session_ref, EntryKind::Card, &text);
            }
            "tool.html" => {
                let Some(session_ref) = payload.get("sessionRef").and_then(Value::as_str) else {
                    return;
                };
                self.record_card_url(session_ref, payload);
                let blocks = payload.get("blocks").and_then(Value::as_array);
                let text = blocks
                    .into_iter()
                    .flatten()
                    .filter_map(|block| {
                        let content = block.get("content")?.as_str()?;
                        Some(match block.get("contentType").and_then(Value::as_str) {
                            Some("html") => html_to_text(content),
                            Some("image") => format!("[image] {content}"),
                            _ => content.to_string(),
                        })
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                self.push(session_ref, EntryKind::Card, &text);
            }
            "skill.state" => {
                let Some(session_ref) = payload.get("sessionRef").and_then(Value::as_str) else {
                    return;
                };
                let phase = payload.get("phase").and_then(Value::as_str).unwrap_or("");
                let steps = payload.get("steps").and_then(Value::as_u64).unwrap_or(0);
                if phase == "active" {
                    let step = steps.saturating_add(1);
                    if self.skill_steps.insert(session_ref.to_string(), step) != Some(step) {
                        self.revision += 1;
                    }
                } else if self.skill_steps.remove(session_ref).is_some() {
                    self.revision += 1;
                }
                // Per-step events are progress noise; only terminal states
                // earn a transcript entry.
                let text = match phase {
                    "done" => format!("SKILL.state: done after {steps} steps"),
                    "blocked" => format!("SKILL.state: blocked after {steps} steps"),
                    _ => return,
                };
                self.push(session_ref, EntryKind::Card, &text);
            }
            "tui.models" => self.receive_models(payload),
            "tui.loop" => self.receive_loop_budgets(payload),
            "tui.skills" => self.receive_skills(payload),
            "tui.mcp" => self.receive_mcp(payload),
            "tui.mcp.output" => self.receive_mcp_output(payload),
            "skill.loaded" | "tool.monitor" | "tool.woken" => {
                if let (Some(session_ref), Some(text)) =
                    (payload["sessionRef"].as_str(), payload["text"].as_str())
                {
                    // jcode woke the model already in use, so its report holds.
                    if event == "tool.woken" && self.runtime.contains_key(session_ref) {
                        self.turn_runtime.insert(session_ref.to_string());
                    }
                    self.push(session_ref, EntryKind::Card, text);
                }
            }
            "plan.mode" => {
                if let (Some(id), Some(active)) = (
                    payload.get("sessionId").and_then(Value::as_str),
                    payload.get("active").and_then(Value::as_bool),
                ) && self.plan_modes.insert(id.to_string(), active) != Some(active)
                {
                    self.revision += 1;
                }
            }
            _ => {}
        }
    }

    fn apply_sessions(&mut self, payload: &Value) {
        let Some(sessions) = payload
            .get("sessions")
            .and_then(|s| Vec::<SessionView>::deserialize(s).ok())
        else {
            return;
        };
        let focused = self
            .pending_select
            .take()
            .or_else(|| self.current().map(|s| s.id.clone()));
        for session in sessions
            .iter()
            .filter(|session| matches!(session.status, SessionStatus::Idle | SessionStatus::Error))
        {
            if self.turn_starts.contains_key(&session.id)
                && let Some(entries) = self.transcripts.get_mut(&session.native_ref)
            {
                for tool in entries
                    .iter_mut()
                    .filter_map(|entry| entry.tool.as_mut())
                    .filter(|tool| tool.state == ToolState::Running)
                {
                    tool.finish(Some("tool did not finish"));
                }
            }
        }
        self.turn_starts.retain(|id, _| {
            sessions.iter().any(|session| {
                session.id == *id
                    && matches!(
                        session.status,
                        SessionStatus::Running | SessionStatus::WaitingForInput
                    )
            })
        });
        self.turn_runtime.retain(|native_ref| {
            sessions.iter().any(|session| {
                session.native_ref == *native_ref && self.turn_starts.contains_key(&session.id)
            })
        });
        for session in &sessions {
            if self
                .sessions
                .iter()
                .any(|previous| previous.id == session.id && previous.model != session.model)
            {
                self.usage.remove(&session.native_ref);
            }
            if matches!(
                session.status,
                SessionStatus::Running | SessionStatus::WaitingForInput
            ) {
                self.turn_starts
                    .entry(session.id.clone())
                    .or_insert_with(Instant::now);
            }
        }
        let selected = focused
            .and_then(|id| sessions.iter().position(|s| s.id == id))
            .unwrap_or(0);
        if self.sessions != sessions || self.selected != selected {
            self.sessions = sessions;
            self.selected = selected;
            self.invalidate_transcript();
        }
        self.close_foreign_list();
    }

    fn apply_stream(&mut self, payload: &Value) {
        let Some(session_ref) = payload["sessionRef"].as_str() else {
            return;
        };
        self.loop_stream(session_ref, payload);
        if let Ok(tool) = ToolBlock::deserialize(&payload["tool"]) {
            self.update_tool(session_ref, tool);
        } else if let Ok(usage) = TokenUsage::deserialize(&payload["usage"]) {
            if self.usage.get(session_ref) != Some(&usage) {
                self.usage.insert(session_ref.to_string(), usage);
                self.revision += 1;
            }
        } else if let Some(text) = payload["text"].as_str() {
            if payload["notice"] == true {
                self.push(session_ref, EntryKind::Notice, text);
            } else if payload["error"] == true {
                self.push(session_ref, EntryKind::Failure, text);
            } else if let Ok(category) = VisibilityCategory::deserialize(&payload["category"]) {
                self.push(session_ref, EntryKind::Output(category), text);
            }
        }
    }

    /// Replace a transcript with the stored conversation.
    fn restore_transcript(&mut self, payload: &Value) {
        let (Some(session_ref), Ok(events)) = (
            payload["sessionRef"].as_str(),
            Vec::<(String, Value)>::deserialize(&payload["events"]),
        ) else {
            return;
        };
        self.transcripts.remove(session_ref);
        for (event, payload) in &events {
            if let Ok(tool) = ToolBlock::deserialize(&payload["tool"]) {
                // Never an update: earlier turns can have used the same call id.
                let entries = self.transcripts.entry(session_ref.to_string()).or_default();
                entries.push(Entry {
                    kind: EntryKind::Tool,
                    text: String::new(),
                    tool: Some(tool),
                });
                trim_transcript(entries);
            } else if event == "prompt" {
                let text = payload["text"].as_str().unwrap_or_default();
                self.push(session_ref, EntryKind::Prompt, text);
            } else {
                self.apply_event(event, payload);
            }
        }
        self.scroll = None;
        self.invalidate_transcript();
    }

    fn update_tool(&mut self, session_ref: &str, mut tool: ToolBlock) {
        let turn_start = self
            .sessions
            .iter()
            .find(|session| session.native_ref == session_ref)
            .and_then(|session| self.turn_starts.get(&session.id))
            .copied();
        let entries = self.transcripts.entry(session_ref.to_string()).or_default();
        if let Some(previous) = entries
            .iter_mut()
            .rev()
            .filter_map(|entry| entry.tool.as_mut())
            .find(|previous| {
                !tool.call_id.is_empty()
                    && previous.call_id == tool.call_id
                    && turn_start.is_none_or(|start| previous.started >= start)
            })
        {
            // Custom tools report their result before the SDK echoes ToolDone.
            if previous.state != ToolState::Running {
                return;
            }
            if tool.input.is_empty() {
                tool.input.clone_from(&previous.input);
                tool.display_argument.clone_from(&previous.display_argument);
            }
            if tool.output.is_empty() {
                tool.output.clone_from(&previous.output);
                tool.digest.clone_from(&previous.digest);
            }
            tool.started = previous.started;
            if *previous == tool {
                return;
            }
            *previous = tool;
        } else {
            entries.push(Entry {
                kind: EntryKind::Tool,
                text: String::new(),
                tool: Some(tool),
            });
        }
        trim_transcript(entries);
        self.invalidate_transcript();
    }

    fn record_card_url(&mut self, session_ref: &str, payload: &Value) {
        if let Some(url) = payload.get("browserUrl").and_then(Value::as_str) {
            self.card_urls
                .insert(session_ref.to_string(), url.to_string());
        }
    }

    fn remove_question(&mut self, request_id: &str) {
        let before = self.questions.first().map(|q| q.request_id.clone());
        let count = self.questions.len();
        self.questions.retain(|q| q.request_id != request_id);
        self.revision += u64::from(count != self.questions.len());
        if self.questions.first().map(|q| &q.request_id) != before.as_ref() {
            self.option_cursor = 0;
            self.question_scroll = None;
            self.question_viewport.set((0, 0, 0));
            self.question_answer.clear();
        }
        if self.questions.is_empty() && self.focus == Focus::Question {
            self.focus = if self.login.is_some() {
                Focus::Login
            } else if self.mcp_add.is_some() {
                Focus::McpAdd
            } else if self.choices.is_some() {
                Focus::Choices
            } else {
                Focus::Input
            };
        }
    }

    /// Append to a transcript; consecutive output of one category joins the
    /// same entry, as the stream delivers it in pieces.
    pub(crate) fn push(&mut self, session_ref: &str, kind: EntryKind, text: &str) {
        if text.is_empty() {
            return;
        }
        self.invalidate_transcript();
        let entries = self.transcripts.entry(session_ref.to_string()).or_default();
        match entries.last_mut() {
            Some(last) if last.kind == kind && matches!(kind, EntryKind::Output(_)) => {
                last.text.push_str(text);
            }
            _ => entries.push(Entry {
                kind,
                text: text.to_string(),
                tool: None,
            }),
        }
        trim_transcript(entries);
    }

    /// Handle one key press; returns the backend call it asks for, if any.
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> (Option<Action>, bool) {
        let before = self.key_state();
        let action = self.on_key(key);
        (action, self.key_state() != before)
    }

    /// Insert pasted text into the focused text field. Pasting never submits.
    pub(crate) fn on_paste(&mut self, text: &str) -> Option<Action> {
        self.quit_armed = None;
        if self.focus == Focus::Choices
            && let Some(list) = self.choices.as_mut()
        {
            // The filter is on screen, and a key is what gets pasted at a
            // login: a Provider name is typed.
            if list.kind.is_auth() {
                return None;
            }
            list.edit_filter(|filter| filter.extend(text.chars().filter(|c| !c.is_control())));
            self.revision += 1;
            return None;
        }
        let question = self.questions.first();
        let answering = self.focus == Focus::Question && question.is_some_and(|q| !q.permission);
        // While a login is open, a paste goes to it or to a focused answer:
        // never to the composer.
        if self.login.is_some() && !answering {
            self.paste_into_panel(text);
            return None;
        }
        if self.mcp_add.is_some() && !answering {
            self.paste_into_mcp_add(text);
            return None;
        }
        if answering {
            self.question_answer.insert(text);
            self.question_scroll = None;
            return None;
        }
        self.focus = Focus::Input;
        let typing_command = self.typing_command();
        let naming = self.naming_mcp_server();
        self.input.insert(text);
        self.load_files();
        self.refresh_skills(typing_command)
            .or_else(|| self.refresh_mcp_names(naming))
    }

    /// List the workspace once a path is asked for.
    fn load_files(&mut self) {
        if matches!(self.input.query(), Some((_, Query::File(_)))) {
            let root = self.current().map_or_else(
                || self.workspace.clone().into(),
                |session| session.workspace.path.clone(),
            );
            self.files.load(&root);
        }
    }

    /// Suggestions for the word at the cursor, best match first.
    pub(crate) fn suggestions(&self) -> Vec<Suggestion<'_>> {
        if self.focus != Focus::Input {
            return Vec::new();
        }
        match self.input.query() {
            None => Vec::new(),
            Some((_, Query::McpSubcommand(typed))) => Self::mcp_subcommands(typed),
            Some((_, Query::McpServer { action, typed })) => self.mcp_servers(action, typed),
            Some((_, Query::Command(typed))) => {
                let mut offered: Vec<_> = COMMANDS
                    .iter()
                    .filter(|(name, ..)| name.starts_with(typed))
                    .map(|(word, arguments, description)| Suggestion {
                        prefix: "/",
                        word,
                        arguments,
                        description,
                        scope: None,
                    })
                    .chain(self.skill_suggestions(typed))
                    .collect();
                // So that Enter runs the skill that was typed in full, not a
                // command whose name only starts like it.
                if let Some(exact) = offered.iter().position(|offer| offer.word == typed) {
                    offered[..=exact].rotate_right(1);
                }
                offered
            }
            Some((_, Query::File(typed))) => {
                let typed = typed.to_lowercase();
                let mut paths: Vec<_> = self
                    .files
                    .files()
                    .iter()
                    .filter_map(|path| {
                        let lower = path.to_lowercase();
                        let at = lower.find(&typed)?;
                        let name = lower.rfind('/').map_or(0, |slash| slash + 1);
                        let rank = if lower[name..].starts_with(&typed) {
                            0
                        } else {
                            1 + u8::from(at > 0)
                        };
                        Some((rank, path.as_str()))
                    })
                    .collect();
                paths.sort_by_key(|(rank, _)| *rank);
                paths
                    .into_iter()
                    .map(|(_, word)| Suggestion {
                        prefix: "@",
                        word,
                        arguments: "",
                        description: "",
                        scope: None,
                    })
                    .collect()
            }
        }
    }

    /// Keys of the open suggestion list; false leaves the key to the composer.
    /// On Enter, put the highlighted command into the field. True when it still
    /// needs an argument, so that there is nothing to run yet.
    fn complete_command(&mut self) -> bool {
        let suggestions = self.suggestions();
        let Some(command) = suggestions
            .get(self.input.selected.min(suggestions.len().saturating_sub(1)))
            .filter(|suggestion| suggestion.prefix != "@")
        else {
            return false;
        };
        let word = format!("{}{}", command.prefix, command.word);
        let needs_argument = !command.arguments.is_empty() && !command.arguments.starts_with('[');
        let Some((range, query)) = self.input.query() else {
            return false;
        };
        // `/mcp ` with no word behind it opens the list.
        if range.is_empty() && matches!(query, Query::McpSubcommand(_)) {
            return false;
        }
        // With arguments behind the word, run what was typed.
        if !self.input.text()[range.end..].trim().is_empty() {
            return false;
        }
        self.input.complete(range, &word);
        needs_argument
    }

    fn on_suggestion_key(&mut self, key: KeyEvent) -> bool {
        if !matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Esc
        ) {
            return false;
        }
        let suggestions = self.suggestions();
        let Some(last) = suggestions.len().checked_sub(1) else {
            return false;
        };
        let selected = self.input.selected.min(last);
        match key.code {
            KeyCode::Up => self.input.select(selected.saturating_sub(1)),
            KeyCode::Down => self.input.select((selected + 1).min(last)),
            KeyCode::Tab => {
                let word = format!(
                    "{}{}",
                    suggestions[selected].prefix, suggestions[selected].word
                );
                if let Some((range, _)) = self.input.query() {
                    self.input.complete(range, &word);
                }
            }
            _ => self.input.dismiss(),
        }
        true
    }

    fn key_state(&self) -> impl PartialEq + use<> {
        let panel = &self.workflows;
        (
            self.revision,
            (self.input.revision, self.question_answer.revision),
            self.notice.clone(),
            self.focus,
            self.scroll,
            self.option_cursor,
            self.question_scroll,
            (self.quit_armed, self.quit),
            (
                panel.open,
                panel.run,
                panel.phase,
                panel.agent,
                panel.level,
                panel.filter,
                panel.detail_scroll,
                panel.detail_expanded,
            ),
        )
    }

    #[allow(clippy::too_many_lines)]
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        // The keyboard protocol may report Shift+Tab as a shifted Tab.
        let mut key = key;
        if key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT) {
            key.code = KeyCode::BackTab;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Every key disarms; only Ctrl+C arms again.
        let armed = self
            .quit_armed
            .take()
            .is_some_and(|until| Instant::now() < until);
        match key.code {
            KeyCode::Char('c') if ctrl => return self.on_ctrl_c(armed),
            KeyCode::Char('d')
                if ctrl
                    && !matches!(self.focus, Focus::Login | Focus::McpAdd)
                    && self.input.is_empty()
                    && self.question_answer.is_empty() =>
            {
                self.quit = true;
                return None;
            }
            KeyCode::Char('e') if ctrl => {
                self.expanded = !self.expanded;
                self.invalidate_transcript();
                return None;
            }
            _ => {}
        }
        if self.focus == Focus::Question
            && !self.questions.is_empty()
            && key.modifiers == KeyModifiers::SHIFT
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let (_, _, height) = self.question_viewport.get();
            let page = i16::try_from(height.saturating_sub(1).max(1)).unwrap_or(i16::MAX);
            self.scroll_question(if key.code == KeyCode::PageUp {
                -page
            } else {
                page
            });
            return None;
        }
        let naming = self.naming_mcp_server();
        if self.on_suggestion_key(key) {
            return self.refresh_mcp_names(naming);
        }
        // Unmodified paging scrolls the transcript in every focus.
        match key.code {
            KeyCode::PageUp => {
                self.scroll_transcript(-10);
                return None;
            }
            KeyCode::PageDown => {
                self.scroll_transcript(10);
                return None;
            }
            // At the tail, End belongs to the composer.
            KeyCode::End if self.scroll.is_some() => {
                self.scroll = None;
                return None;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                let backwards = key.code == KeyCode::BackTab;
                if self.nothing_open() && (key.modifiers - KeyModifiers::SHIFT).is_empty() {
                    return self.switch_setting(backwards);
                }
                self.cycle_focus(backwards);
                return None;
            }
            _ => {}
        }
        match self.focus {
            Focus::Question if !self.questions.is_empty() => return self.on_question_key(key),
            Focus::Workflows if self.workflows.open => return self.on_workflows_key(key),
            Focus::Choices if self.choices.is_some() => return self.on_list_key(key),
            Focus::Login if self.login.is_some() => return self.on_login_key(key),
            Focus::McpAdd if self.mcp_add.is_some() => return self.on_mcp_add_key(key),
            _ => {}
        }
        if key.code == KeyCode::Esc {
            if self.login_open() {
                return self.cancel_login();
            }
            if self.mcp_add.is_some() {
                return self.cancel_mcp_add();
            }
            return self.interrupt_turn();
        }
        if key.code == KeyCode::Char('?')
            && (key.modifiers - KeyModifiers::SHIFT).is_empty()
            && self.can_open_help()
        {
            self.notice = None;
            return self.command("help");
        }
        if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT) {
            let naming = self.naming_mcp_server();
            if self.complete_command() {
                return self.refresh_mcp_names(naming);
            }
            return self.submit();
        }
        let typing_command = self.typing_command();
        let naming = self.naming_mcp_server();
        self.input.on_key(key);
        self.load_files();
        self.refresh_skills(typing_command)
            .or_else(|| self.refresh_mcp_names(naming))
    }

    /// Ctrl+C. `armed`: the second press in a row quits. With a login open
    /// it cancels the login only; else it interrupts or clears.
    fn on_ctrl_c(&mut self, armed: bool) -> Option<Action> {
        if armed {
            self.quit = true;
            return None;
        }
        self.quit_armed = Some(Instant::now() + QUIT_WINDOW);
        if self.login_open() {
            return self.cancel_login();
        }
        if self.mcp_add.is_some() {
            return self.cancel_mcp_add();
        }
        if self.choices.is_some() {
            self.close_list();
        }
        self.interrupt()
    }

    /// No suggestion, question, permission request, pane, list or login.
    fn nothing_open(&self) -> bool {
        self.suggestions().is_empty()
            && self.questions.is_empty()
            && !self.workflows.open
            && self.choices.is_none()
            && !self.login_open()
            && self.mcp_add.is_none()
    }

    /// Tab switches the mode, Shift+Tab the reasoning effort.
    fn switch_setting(&mut self, effort: bool) -> Option<Action> {
        let Some(session) = self.current() else {
            // A narrow footer cuts a notice off; the transcript wraps it.
            self.command_diagnostic("No Session selected".to_string());
            return None;
        };
        let id = session.id.clone();
        Some(if effort {
            Action::CycleEffort(id)
        } else {
            Action::CycleMode(id)
        })
    }

    /// Cycle keyboard focus through the open surfaces: input, the workflows
    /// pane and the argument list when open, the question pane while a
    /// question waits.
    fn cycle_focus(&mut self, backwards: bool) {
        // The composer is out of reach while a login is open, so that a key
        // cannot end up in it.
        let mut surfaces = vec![self.home_focus()];
        if self.workflows.open {
            surfaces.push(Focus::Workflows);
        }
        if self.choices.is_some() {
            surfaces.push(Focus::Choices);
        }
        if !self.questions.is_empty() {
            surfaces.push(Focus::Question);
        }
        let current = surfaces
            .iter()
            .position(|surface| *surface == self.focus)
            .unwrap_or(0)
            .cast_signed();
        let len = surfaces.len().cast_signed();
        let step = if backwards { -1 } else { 1 };
        let next = (current + step).rem_euclid(len).cast_unsigned();
        self.focus = surfaces[next];
    }

    /// Open the list of `kind` and give it the keys; `/model` first loads it.
    fn open_list(&mut self, kind: ListKind) -> Option<Action> {
        let session_id = self.current().map(|session| session.id.clone());
        // `/show` changes what this terminal shows, so it needs no Session.
        if session_id.is_none() && kind != ListKind::Show {
            self.notice = Some("No Session selected".to_string());
            return None;
        }
        if self.choices.is_some() {
            self.notice = Some("A list is already open: Tab to it, Esc closes it".to_string());
            return None;
        }
        let mut list = ChoiceList::new(kind, session_id.clone());
        let load = session_id
            .filter(|_| kind == ListKind::Model)
            .map(|session_id| {
                self.last_request += 1;
                list.loading = Some(self.last_request);
                Action::ListModels {
                    session_id,
                    request: self.last_request,
                }
            });
        self.choices = Some(list);
        self.focus = Focus::Choices;
        self.revision += 1;
        load
    }

    /// Where the keys go when a list or pane closes: the composer is out of
    /// reach while a login is open.
    fn home_focus(&self) -> Focus {
        if self.login.is_some() {
            Focus::Login
        } else if self.mcp_add.is_some() {
            Focus::McpAdd
        } else {
            Focus::Input
        }
    }

    fn close_list(&mut self) {
        self.choices = None;
        self.focus = self.home_focus();
        self.revision += 1;
    }

    /// Another Session is shown: its list would act on the wrong one.
    fn close_foreign_list(&mut self) {
        let session = self.current().map(|session| session.id.as_str());
        if self
            .choices
            .as_ref()
            .is_none_or(|list| list.kind.is_auth() || list.session_id.as_deref() == session)
        {
            return;
        }
        let question = self.focus == Focus::Question;
        self.close_list();
        if question {
            self.focus = Focus::Question;
        }
    }

    fn receive_models(&mut self, payload: &Value) {
        let waiting = self
            .choices
            .as_mut()
            .filter(|list| list.loading.is_some() && list.loading == payload["request"].as_u64());
        let Some(list) = waiting else {
            return;
        };
        if let Ok(models) = Vec::<Choice>::deserialize(&payload["models"]) {
            let names = models
                .iter()
                .map(|choice| (choice.value.clone(), choice.name.clone()));
            self.shown_names.extend(names);
            list.fill(models);
            self.revision += 1;
            if let Some(problem) = payload["problem"].as_str() {
                self.command_diagnostic(problem.to_string());
            }
            return;
        }
        self.close_list();
        if self.input.is_empty() {
            self.input.insert("/model ");
        }
        let error = payload["error"].as_str().unwrap_or("no reply");
        self.command_diagnostic(format!("could not list models: {error}"));
    }

    /// Keys of the argument list; while it loads only Esc does something.
    fn on_list_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.code == KeyCode::Esc {
            if self.login_open() {
                return self.cancel_login();
            }
            self.close_list();
            return None;
        }
        let list = self.choices.as_mut()?;
        if list.loading.is_some() {
            return None;
        }
        match key.code {
            KeyCode::Up => list.move_cursor(true),
            KeyCode::Down => list.move_cursor(false),
            KeyCode::Backspace => list.edit_filter(|filter| {
                filter.pop();
            }),
            KeyCode::Char(c) if (key.modifiers - KeyModifiers::SHIFT).is_empty() => {
                list.edit_filter(|filter| filter.push(c));
            }
            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                return self.choose();
            }
            _ => return None,
        }
        self.revision += 1;
        None
    }

    /// Run the command with the highlighted argument, as if it had been typed.
    fn choose(&mut self) -> Option<Action> {
        let list = self.choices.as_ref()?;
        let value = list.selected()?.value.clone();
        let (kind, session_id) = (list.kind, list.session_id.clone());
        let command = match kind {
            ListKind::Mcp => return self.choose_mcp_server(&value),
            ListKind::McpActions => return self.choose_mcp_action(&value),
            ListKind::Login | ListKind::Logout => return self.choose_provider(kind, &value),
            ListKind::Show => {
                let category = SHOW_CATEGORIES.into_iter().find(|c| *c == value)?;
                self.choices = Some(ChoiceList::new(ListKind::ShowMode(category), session_id));
                self.revision += 1;
                return None;
            }
            // A route's name may hold spaces, which the command line splits.
            ListKind::Model => {
                self.close_list();
                self.notice = None;
                return Some(Action::SetModel {
                    session_id: session_id?,
                    model: value,
                });
            }
            ListKind::Effort => format!("effort {value}"),
            ListKind::Mode => format!("mode {value}"),
            ListKind::Plan => format!("plan {value}"),
            ListKind::ShowMode(category) => format!("show {category} {value}"),
        };
        self.close_list();
        self.notice = None;
        self.command(&command)
    }

    /// Scroll the transcript by `delta` rows; reaching the tail follows it.
    pub(crate) fn scroll_transcript(&mut self, delta: i16) {
        let tail = self.transcript_tail.get();
        let top = self.scroll.unwrap_or(tail).min(tail);
        self.scroll = Some(top.saturating_add_signed(delta)).filter(|top| *top < tail);
    }

    fn scroll_question(&mut self, delta: i16) {
        let (visible, max, _) = self.question_viewport.get();
        let offset = self.question_scroll.unwrap_or(visible).min(max);
        self.question_scroll = Some(offset.saturating_add_signed(delta).min(max));
    }

    fn on_question_key(&mut self, key: KeyEvent) -> Option<Action> {
        let question = &self.questions[0];
        let options = question.options.as_ref().map_or(0, Vec::len);
        if self.question_answer.is_empty()
            && key.modifiers.is_empty()
            && let KeyCode::Char(digit @ '1'..='9') = key.code
            && let Some(answer) = question
                .options
                .as_ref()
                .and_then(|options| options.get((digit as usize) - ('1' as usize)))
        {
            let request_id = question.request_id.clone();
            let answer = answer.clone();
            self.remove_question(&request_id);
            return Some(Action::Answer { request_id, answer });
        }
        match key.code {
            // A typed answer takes the arrows until its first or last row.
            KeyCode::Up | KeyCode::Down
                if !self.question_answer.is_empty()
                    && self.question_answer.move_row(key.code == KeyCode::Up) =>
            {
                self.question_scroll = None;
            }
            KeyCode::Up if options == 0 => self.scroll_question(-1),
            KeyCode::Down if options == 0 => self.scroll_question(1),
            KeyCode::Up if self.option_cursor > 0 => {
                self.option_cursor -= 1;
                self.question_scroll = None;
            }
            KeyCode::Down if self.option_cursor + 1 < options => {
                self.option_cursor += 1;
                self.question_scroll = None;
            }
            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                let question = &self.questions[0];
                let typed = self.question_answer.text().trim();
                let answer = if typed.is_empty() {
                    question.options.as_ref()?.get(self.option_cursor)?.clone()
                } else {
                    typed.to_string()
                };
                let request_id = question.request_id.clone();
                self.remove_question(&request_id);
                return Some(Action::Answer { request_id, answer });
            }
            KeyCode::Up | KeyCode::Down => {}
            _ if self.questions[0].permission => {}
            _ => {
                let revision = self.question_answer.revision;
                self.question_answer.on_key(key);
                if self.question_answer.revision != revision {
                    self.question_scroll = None;
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_lines)] // one match arm per key; splitting scatters the contract
    fn on_workflows_key(&mut self, key: KeyEvent) -> Option<Action> {
        let home = self.home_focus();
        let panel = &mut self.workflows;
        match key.code {
            KeyCode::Esc => {
                match panel.level {
                    WfLevel::Runs => {
                        panel.open = false;
                        self.focus = home;
                    }
                    WfLevel::Phases => panel.level = WfLevel::Runs,
                    WfLevel::Agents => panel.level = WfLevel::Phases,
                    WfLevel::Detail => panel.level = WfLevel::Agents,
                }
                panel.detail_scroll = 0;
            }
            KeyCode::Left => match panel.level {
                WfLevel::Phases => panel.level = WfLevel::Runs,
                WfLevel::Agents => panel.level = WfLevel::Phases,
                WfLevel::Detail => panel.level = WfLevel::Agents,
                WfLevel::Runs => {}
            },
            KeyCode::Up => match panel.level {
                WfLevel::Runs => panel.run = panel.run.saturating_sub(1),
                WfLevel::Phases => panel.phase = panel.phase.saturating_sub(1),
                WfLevel::Agents => panel.agent = panel.agent.saturating_sub(1),
                WfLevel::Detail => panel.detail_scroll = panel.detail_scroll.saturating_sub(1),
            },
            KeyCode::Down => match panel.level {
                WfLevel::Runs => {
                    if panel.run + 1 < panel.runs.len() {
                        panel.run += 1;
                    }
                }
                WfLevel::Phases => {
                    if panel.phase + 1 < panel.phases().len() {
                        panel.phase += 1;
                    }
                }
                WfLevel::Agents => {
                    if panel.agent + 1 < panel.agents().len() {
                        panel.agent += 1;
                    }
                }
                WfLevel::Detail => panel.detail_scroll = panel.detail_scroll.saturating_add(1),
            },
            KeyCode::Enter | KeyCode::Right => match panel.level {
                WfLevel::Runs => {
                    if panel.current_run().is_some() {
                        panel.level = WfLevel::Phases;
                        panel.phase = 0;
                        panel.agent = 0;
                    }
                }
                WfLevel::Phases => {
                    panel.level = WfLevel::Agents;
                    panel.agent = 0;
                }
                WfLevel::Agents => {
                    if !panel.agents().is_empty() {
                        panel.level = WfLevel::Detail;
                        panel.detail_scroll = 0;
                        panel.detail_expanded = false;
                    }
                }
                WfLevel::Detail => panel.detail_expanded = !panel.detail_expanded,
            },
            KeyCode::Char('j') if panel.level == WfLevel::Detail => {
                panel.detail_scroll = panel.detail_scroll.saturating_add(1);
            }
            KeyCode::Char('k') if panel.level == WfLevel::Detail => {
                panel.detail_scroll = panel.detail_scroll.saturating_sub(1);
            }
            KeyCode::Char('f') if panel.level == WfLevel::Agents => {
                panel.filter = (panel.filter + 1) % 6;
                panel.agent = 0;
            }
            KeyCode::Char('p') => {
                if let Some(run) = panel.current_run() {
                    return Some(Action::WorkflowPause(run.id.clone()));
                }
            }
            KeyCode::Char('s') => {
                if let Some(run) = panel.current_run() {
                    return Some(Action::WorkflowSave(run.id.clone()));
                }
            }
            KeyCode::Char('x') => match panel.level {
                WfLevel::Agents | WfLevel::Detail => {
                    let seq = panel.agents().get(panel.agent).map(|agent| agent.seq);
                    let run_id = panel.current_run().map(|run| run.id.clone());
                    if let (Some(run_id), Some(seq)) = (run_id, seq) {
                        return Some(Action::WorkflowStopAgent(run_id, seq));
                    }
                }
                WfLevel::Runs | WfLevel::Phases => {
                    if let Some(run) = panel.current_run() {
                        return Some(Action::WorkflowStopRun(run.id.clone()));
                    }
                }
            },
            KeyCode::Char('r')
                if panel.level == WfLevel::Agents || panel.level == WfLevel::Detail =>
            {
                let seq = panel.agents().get(panel.agent).map(|agent| agent.seq);
                let run_id = panel.current_run().map(|run| run.id.clone());
                if let (Some(run_id), Some(seq)) = (run_id, seq) {
                    return Some(Action::WorkflowRestartAgent(run_id, seq));
                }
            }
            _ => {}
        }
        None
    }

    /// Forget a first Ctrl+C that is too old; true when the screen changes.
    pub(crate) fn expire_quit(&mut self, now: Instant) -> bool {
        self.quit_armed.take_if(|until| now >= *until).is_some()
    }

    /// Ctrl+C: interrupt a turn that runs or is on its way, else clear the
    /// message.
    fn interrupt(&mut self) -> Option<Action> {
        let on_its_way = self.pending().next().is_some();
        let live = self
            .current()
            .filter(|session| session.is_busy() || on_its_way)
            .map(|session| Action::Interrupt(session.id.clone()));
        match &live {
            Some(Action::Interrupt(id)) => self.loop_interrupted(id),
            _ => self.input.clear(),
        }
        live
    }

    fn interrupt_turn(&mut self) -> Option<Action> {
        let session = self.current().filter(|session| session.is_busy())?;
        let id = session.id.clone();
        self.loop_interrupted(&id);
        Some(Action::Interrupt(id))
    }

    /// A line that is no failure, in the transcript.
    pub(crate) fn announce(&mut self, text: &str) {
        let native_ref = self
            .current()
            .map(|session| session.native_ref.clone())
            .unwrap_or_default();
        self.push(&native_ref, EntryKind::Notice, text);
    }

    pub(crate) fn command_diagnostic(&mut self, text: String) {
        // Without a Session the transcript shown is the one of the empty ref.
        let native_ref = self
            .current()
            .map(|session| session.native_ref.clone())
            .unwrap_or_default();
        self.push(&native_ref, EntryKind::Failure, &text);
        self.scroll = None;
        self.notice = Some(text);
    }

    fn submit(&mut self) -> Option<Action> {
        let command = self.input.text().trim_start().starts_with('/');
        if self.current().is_none() && !command && !self.input.text().trim().is_empty() {
            self.notice = Some("No Session yet: /new creates one".to_string());
            return None;
        }
        // Moved out while the composer changes.
        let cache = std::mem::take(&mut self.skills);
        let line = self.input.submit(|line| {
            login::may_remember(line)
                || crate::skills::invocation(line.trim())
                    .is_some_and(|(name, _)| !login::is_command(name) && cache.has(name))
        });
        self.skills = cache;
        let line = line.as_str();
        if line.is_empty() {
            return None;
        }
        self.notice = None;
        if let Some(command) = line.strip_prefix('/') {
            let action = self.command(command);
            if let Some(diagnostic) = self.notice.take() {
                self.command_diagnostic(diagnostic);
            }
            if matches!(action, Some(Action::Mcp(_))) {
                self.show_progress(action.as_ref());
            }
            return action;
        }
        self.send_input(line)
    }

    /// Accept `text` as an input of the current Session: a message, or a
    /// `/name [args]` skill call.
    pub(crate) fn send_input(&mut self, text: &str) -> Option<Action> {
        let session = self.current()?;
        let input = PendingInput {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.id.clone(),
            text: text.to_string(),
            queued: session.is_busy() || self.pending().next().is_some(),
        };
        self.pending.push(input.clone());
        self.invalidate_transcript();
        self.scroll = None;
        Some(Action::Send {
            session_id: input.session_id,
            input_id: input.id,
            text: input.text,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn command(&mut self, command: &str) -> Option<Action> {
        let mut words = command.split_whitespace();
        let name = words.next().unwrap_or("");
        let rest: Vec<&str> = words.collect();
        let session = self.current().map(|s| s.id.clone());
        let need_session = |notice: &mut Option<String>| {
            if session.is_none() {
                *notice = Some("No Session selected".to_string());
            }
            session.clone()
        };
        if login::is_auth_command(name) {
            return self.auth_command(name, &rest);
        }
        // Its instruction keeps the spaces and lines as typed.
        if name == "loop" {
            let arguments = command.trim_start().strip_prefix(name).unwrap_or("");
            return self.loop_command(arguments);
        }
        // Its quotes are read as typed.
        if name == "mcp" && rest.first() == Some(&"add") {
            let after = |text: &str, word: &str| {
                let text = text.trim_start();
                text.strip_prefix(word).unwrap_or(text).to_string()
            };
            return self.mcp_add(&after(&after(command, name), "add"));
        }
        match (name, rest.as_slice()) {
            ("new", [] | [_]) => self.abandon_loop("/new"),
            ("open", [_]) => self.abandon_loop("/open"),
            _ => {}
        }
        match (name, rest.as_slice()) {
            ("quit" | "q", []) => {
                self.quit = true;
                None
            }
            ("help", []) => {
                let session_ref = self
                    .current()
                    .map_or_else(String::new, |session| session.native_ref.clone());
                self.push(&session_ref, EntryKind::Card, HELP);
                self.scroll = None;
                None
            }
            ("new", []) => Some(Action::CreateSession {
                provider: AUTO_PROVIDER.to_string(),
                workspace: self.workspace.clone(),
            }),
            ("new", [provider]) => Some(Action::CreateSession {
                provider: (*provider).to_string(),
                workspace: self.workspace.clone(),
            }),
            ("open", [path]) => Some(Action::OpenWorkspace(absolute(&self.workspace, path))),
            ("resume", []) => need_session(&mut self.notice).map(Action::ResumeSession),
            ("workflows", []) => {
                self.workflows.open = true;
                self.focus = Focus::Workflows;
                self.workflows.level = WfLevel::Runs;
                None
            }
            ("mcp", rest) => self.mcp_command(rest),
            ("monitor", rest) => self.monitor_command(rest),
            ("skills", []) => {
                let session_id = need_session(&mut self.notice)?;
                Some(self.list_skills(session_id, true))
            }
            ("model", []) => self.open_list(ListKind::Model),
            ("effort", []) => self.open_list(ListKind::Effort),
            ("mode", []) => self.open_list(ListKind::Mode),
            ("plan", []) => self.open_list(ListKind::Plan),
            ("show", []) => self.open_list(ListKind::Show),
            ("mode", [mode]) => need_session(&mut self.notice).map(|session_id| Action::SetMode {
                session_id,
                mode: (*mode).to_string(),
            }),
            ("browse", []) => {
                let Some(session) = self.current() else {
                    self.notice = Some("No Session selected".to_string());
                    return None;
                };
                if let Some(url) = self.card_urls.get(&session.native_ref) {
                    return Some(Action::Browse(url.clone()));
                }
                self.notice = Some("No card yet in this Session".to_string());
                None
            }
            ("copy", []) => {
                let session = self.current().map_or("", |s| s.native_ref.as_str());
                let latest = self
                    .transcript(session)
                    .iter()
                    .rev()
                    .find(|entry| entry.kind == EntryKind::Output(VisibilityCategory::UserOutput))
                    .map(|entry| entry.text.trim_end().to_string());
                if latest.is_none() {
                    self.notice = Some("No response to copy yet".to_string());
                }
                self.clipboard = latest;
                self.clipboard_label = None;
                None
            }
            ("model", [model]) => {
                need_session(&mut self.notice).map(|session_id| Action::SetModel {
                    session_id,
                    model: (*model).to_string(),
                })
            }
            ("effort", [level]) => {
                let Ok(effort) = ReasoningEffort::deserialize(Value::from(*level)) else {
                    self.notice = Some(format!(
                        "Unknown effort {level}: none | minimal | low | medium | high | xhigh | max"
                    ));
                    return None;
                };
                need_session(&mut self.notice)
                    .map(|session_id| Action::SetEffort { session_id, effort })
            }
            ("plan", [state @ ("on" | "off")]) => {
                need_session(&mut self.notice).map(|session_id| Action::SetPlanMode {
                    session_id,
                    active: *state == "on",
                })
            }
            ("show", [category, mode]) => {
                let category = match *category {
                    "tool" => VisibilityCategory::ToolCall,
                    "output" => VisibilityCategory::UserOutput,
                    "thought" => VisibilityCategory::Thought,
                    _ => {
                        self.notice = Some("Category: tool|output|thought".to_string());
                        return None;
                    }
                };
                let Ok(mode) = VisibilityMode::deserialize(Value::from(*mode)) else {
                    self.notice = Some("Mode: hidden|rolling|full".to_string());
                    return None;
                };
                self.visibility.set_mode(category, mode);
                self.invalidate_transcript();
                Some(Action::SetVisibility(category, mode))
            }
            _ if self.may_be_skill(name) => {
                need_session(&mut self.notice)?;
                self.send_input(&format!("/{command}"))
            }
            _ => {
                // A mistyped `/login` may carry a key: an unknown command
                // is named without its arguments.
                let shown = if login::is_command(name) {
                    command
                } else {
                    name
                };
                self.notice = Some(format!("Unknown command /{shown} · /help"));
                None
            }
        }
    }
}

/// `/open` paths are relative to the current Workspace.
fn absolute(workspace: &str, path: &str) -> String {
    std::path::Path::new(workspace)
        .join(path)
        .to_string_lossy()
        .into_owned()
}

/// Crude HTML-to-text for the terminal: tags dropped, block tags become line
/// breaks, and the common entities decoded.
#[must_use]
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = &rest[start..];
            break;
        };
        let tag = rest[start + 1..start + end]
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            tag.as_str(),
            "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "ul" | "ol" | "table"
        ) && !out.ends_with('\n')
            && !out.is_empty()
        {
            out.push('\n');
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

fn trim_transcript(entries: &mut Vec<Entry>) {
    fn bytes(entry: &Entry) -> usize {
        entry.text.len()
            + entry.tool.as_ref().map_or(0, |tool| {
                tool.call_id.len()
                    + tool.name.len()
                    + tool.input.len()
                    + tool.display_argument.len()
                    + tool.output.len()
                    + tool.digest.bytes()
                    + tool.error.as_ref().map_or(0, String::len)
            })
    }
    let mut total: usize = entries.iter().map(bytes).sum();
    let mut drop_count = 0;
    for entry in entries.iter().take(entries.len().saturating_sub(1)) {
        if total <= MAX_TRANSCRIPT_BYTES {
            break;
        }
        total -= bytes(entry);
        drop_count += 1;
    }
    entries.drain(..drop_count);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// Answer a request for the skills as an app without any does.
    fn answer_skills(model: &mut Model, action: Option<Action>) -> Option<Action> {
        match action {
            Some(Action::ListSkills {
                session_id,
                request,
                show: false,
            }) => {
                model.apply_event(
                    "tui.skills",
                    &json!({"sessionId": session_id, "request": request, "skills": []}),
                );
                None
            }
            action => action,
        }
    }

    fn type_line(model: &mut Model, line: &str) -> Option<Action> {
        type_draft(model, line);
        model.on_key(key(KeyCode::Enter))
    }

    fn type_draft(model: &mut Model, text: &str) {
        for c in text.chars() {
            let action = model.on_key(key(KeyCode::Char(c)));
            assert_eq!(answer_skills(model, action), None);
        }
    }

    #[allow(clippy::needless_pass_by_value)] // reads as `assert_send(on_key(..), text)`
    fn assert_send(action: Option<Action>, expected: &str) {
        assert!(
            matches!(action, Some(Action::Send { ref text, .. }) if text == expected),
            "expected Send containing {expected:?}, got {action:?}"
        );
    }

    #[test]
    fn composer_newline_keys_do_not_send_until_plain_enter() {
        for newline in [
            ctrl('j'),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
        ] {
            let mut model = with_sessions(&[("a", "idle")]);
            type_draft(&mut model, "first");
            assert_eq!(model.on_key(newline), None, "{newline:?} submitted a turn");
            type_draft(&mut model, "second");
            assert_send(model.on_key(key(KeyCode::Enter)), "first\nsecond");
        }
    }

    #[test]
    fn history_only_takes_vertical_keys_at_composer_boundaries() {
        let mut model = with_sessions(&[("a", "idle")]);
        type_line(&mut model, "previous");
        type_draft(&mut model, "aaa");
        model.on_key(ctrl('j'));
        type_draft(&mut model, "bbb");
        model.on_key(key(KeyCode::Up));
        type_draft(&mut model, "X");
        model.on_key(key(KeyCode::Down));
        assert_send(model.on_key(key(KeyCode::Enter)), "aaaX\nbbb");
    }

    #[test]
    fn free_text_question_supports_multiline_cursor_editing() {
        let mut model = with_sessions(&[("a", "idle")]);
        model.apply_event(
            "tool.question",
            &json!({
                "requestId": "q", "sessionRef": "n-a", "question": "Why?"
            }),
        );
        type_draft(&mut model, "first");
        assert_eq!(model.on_key(ctrl('j')), None);
        type_draft(&mut model, "界尾");
        model.on_key(key(KeyCode::Left));
        type_draft(&mut model, "中");
        let action = model.on_key(key(KeyCode::Enter));
        assert!(
            matches!(action, Some(Action::Answer { ref request_id, ref answer })
            if request_id == "q" && answer == "first\n界中尾"),
            "{action:?}"
        );
    }

    #[test]
    fn a_multiline_paste_keeps_every_line_and_waits_for_enter() {
        let mut model = with_sessions(&[("a", "idle")]);
        type_draft(&mut model, "see: ");
        model.on_paste("最初の行\r\n\r\nthird");
        assert_eq!(model.input, "see: 最初の行\n\nthird");
        assert!(model.transcript("n-a").is_empty(), "the paste submitted");
        assert_send(model.on_key(key(KeyCode::Enter)), "see: 最初の行\n\nthird");
    }

    #[test]
    fn a_paste_goes_to_the_focused_question_and_otherwise_to_the_composer() {
        let mut model = with_workflows();
        model.on_paste("one\ntwo");
        assert_eq!(model.input, "one\ntwo");
        assert_eq!(model.focus, Focus::Input, "the pasted text can be edited");
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n-a", "question": "Why?"}),
        );
        model.on_paste("a\nb");
        assert_eq!(model.question_answer, "a\nb");
        assert_eq!(model.input, "one\ntwo");
    }

    #[test]
    fn arrows_pick_a_suggestion_and_esc_returns_them_to_the_history() {
        let mut model = with_sessions(&[("a", "idle")]);
        type_line(&mut model, "previous");
        type_draft(&mut model, "/mo");
        let words = |model: &Model| -> Vec<String> {
            let list = model.suggestions();
            list.iter().map(|s| s.word.to_string()).collect()
        };
        assert_eq!(words(&model), ["mode", "model", "monitor"]);
        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Tab] {
            model.on_key(key(code));
        }
        assert_eq!(model.input, "/monitor ");
        model.input.clear();
        type_draft(&mut model, "/mo");
        model.on_key(key(KeyCode::Esc));
        assert_eq!(words(&model), [""; 0]);
        assert_eq!(model.input, "/mo", "Esc keeps the draft");
        model.on_key(key(KeyCode::Up));
        assert_eq!(model.input, "previous");
        model.on_key(key(KeyCode::Down));
        type_draft(&mut model, "d");
        assert_eq!(words(&model), ["mode", "model"], "editing reopens the list");
    }

    #[test]
    fn copy_takes_the_whole_latest_response_of_the_current_session() {
        let mut model = with_sessions(&[("a", "idle"), ("b", "idle")]);
        type_line(&mut model, "/copy");
        assert_eq!(model.clipboard, None);
        assert_eq!(model.notice.as_deref(), Some("No response to copy yet"));
        model.visibility.rolling_max_lines = 1;
        for (session, category, text) in [
            ("n-a", "userOutput", "earlier"),
            ("n-a", "toolCall", "a tool"),
            ("n-a", "userOutput", "最新の返答\n"),
            ("n-a", "userOutput", "second line\n"),
            ("n-a", "thought", "a thought"),
            ("n-b", "userOutput", "another session"),
        ] {
            model.apply_event(
                "stream",
                &json!({"sessionRef": session, "category": category, "text": text}),
            );
        }
        type_line(&mut model, "/copy");
        assert_eq!(model.clipboard.as_deref(), Some("最新の返答\nsecond line"));
    }

    fn loading(model: &mut Model) -> u64 {
        match type_line(model, "/model") {
            Some(Action::ListModels { request, .. }) => request,
            other => panic!("{other:?}"),
        }
    }

    fn models(request: u64) -> Value {
        json!({"request": request, "models": [
            {"value": "claude-api:claude-a", "name": "claude-a", "provider": "Anthropic"},
            {"value": "openai-api:gpt-a", "name": "gpt-a", "provider": "OpenAI", "current": true},
        ]})
    }

    fn highlighted(model: &Model) -> Option<&str> {
        let list = model.choices.as_ref()?;
        list.selected().map(|choice| choice.value.as_str())
    }

    fn set_model(value: &str) -> Action {
        Action::SetModel {
            session_id: "a".into(),
            model: value.into(),
        }
    }

    fn ask(model: &mut Model, permission: bool) {
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n-a", "question": "ok?",
                "options": ["yes", "no"], "permission": permission}),
        );
    }

    /// `chooseTest`
    #[test]
    fn a_loaded_model_list_narrows_and_applies_the_choice() {
        let mut model = with_sessions(&[("a", "idle")]);
        let request = loading(&mut model);
        assert_eq!(model.on_key(key(KeyCode::Enter)), None);
        model.apply_event("tui.models", &models(request));
        // The Session's model is highlighted.
        assert_eq!(highlighted(&model), Some("openai-api:gpt-a"));
        model.on_key(key(KeyCode::Up));
        assert_eq!(highlighted(&model), Some("claude-api:claude-a"));
        type_draft(&mut model, "GPT");
        assert_eq!(highlighted(&model), Some("openai-api:gpt-a"));
        type_draft(&mut model, "zz");
        assert_eq!(model.on_key(key(KeyCode::Enter)), None);
        assert!(model.choices.is_some());
        model.on_key(key(KeyCode::Backspace));
        model.on_key(key(KeyCode::Backspace));
        // The provider's name narrows too.
        for _ in 0..3 {
            model.on_key(key(KeyCode::Backspace));
        }
        model.on_paste("anthro");
        assert_eq!(
            model.on_key(key(KeyCode::Enter)),
            Some(set_model("claude-api:claude-a"))
        );
        assert!(model.choices.is_none());
        assert_eq!(model.focus, Focus::Input);
        assert_eq!(model.input, "");
    }

    #[test]
    fn a_model_list_with_a_problem_is_shown_with_its_reason() {
        let mut model = with_sessions(&[("a", "idle")]);
        let mut reply = models(loading(&mut model));
        reply["problem"] = json!("profiles not listed");
        model.apply_event("tui.models", &reply);
        assert_eq!(highlighted(&model), Some("openai-api:gpt-a"));
        assert_eq!(model.notice.as_deref(), Some("profiles not listed"));
    }

    #[test]
    fn a_typed_or_pasted_space_separates_the_words_of_the_filter() {
        let mut model = with_sessions(&[("a", "idle")]);
        let request = loading(&mut model);
        model.apply_event("tui.models", &models(request));
        type_draft(&mut model, "a anthro");
        assert_eq!(model.choices.as_ref().unwrap().filter, "a anthro");
        assert_eq!(highlighted(&model), Some("claude-api:claude-a"));
        model.on_paste(" zz");
        assert_eq!(model.choices.as_ref().unwrap().filter, "a anthro zz");
        assert_eq!(highlighted(&model), None);
    }

    /// `cancelLoadingTest`
    #[test]
    fn a_reply_no_list_waits_for_is_dropped() {
        let mut model = with_sessions(&[("a", "running")]);
        let first = loading(&mut model);
        // Esc closes the list and leaves the turn running.
        assert_eq!(model.on_key(key(KeyCode::Esc)), None);
        model.apply_event("tui.models", &models(first));
        assert!(model.choices.is_none());
        assert_eq!(model.focus, Focus::Input);

        // Ctrl+C closes it and interrupts, as the first press does.
        let second = loading(&mut model);
        assert_eq!(model.on_key(ctrl('c')), Some(Action::Interrupt("a".into())));
        assert!(model.choices.is_none() && model.quit_armed.is_some());
        model.apply_event("tui.models", &models(second));
        assert!(model.choices.is_none());

        // A reply for an earlier list does not fill the next one.
        let third = loading(&mut model);
        model.apply_event("tui.models", &models(second));
        assert_eq!(highlighted(&model), None);
        model.apply_event("tui.models", &models(third));
        assert!(highlighted(&model).is_some());
    }

    /// `failedTest`
    #[test]
    fn a_failed_load_says_why_and_leaves_the_command_to_type() {
        let mut model = with_sessions(&[("a", "idle")]);
        let request = loading(&mut model);
        model.apply_event(
            "tui.models",
            &json!({"request": request, "error": "no daemon"}),
        );
        assert!(model.choices.is_none());
        assert_eq!(model.focus, Focus::Input);
        assert_eq!(model.input, "/model ");
        assert_eq!(
            model.notice.as_deref(),
            Some("could not list models: no daemon")
        );
        assert!(
            model
                .transcript("n-a")
                .iter()
                .any(|entry| entry.kind == EntryKind::Failure)
        );
        type_draft(&mut model, "gpt-a");
        assert_eq!(model.on_key(key(KeyCode::Enter)), Some(set_model("gpt-a")));
    }

    /// `showTest`
    #[test]
    fn show_chooses_the_category_and_then_the_mode() {
        let mut model = with_sessions(&[("a", "idle")]);
        assert_eq!(type_line(&mut model, "/show"), None);
        assert_eq!(model.on_key(key(KeyCode::Enter)), None);
        assert_eq!(
            model.choices.as_ref().map(|list| list.kind),
            Some(ListKind::ShowMode("tool"))
        );
        type_draft(&mut model, "full");
        assert_eq!(
            model.on_key(key(KeyCode::Enter)),
            Some(Action::SetVisibility(
                VisibilityCategory::ToolCall,
                VisibilityMode::Full
            ))
        );
        assert!(model.choices.is_none());
        assert_eq!(type_line(&mut model, "/show"), None);
        assert_eq!(model.on_key(key(KeyCode::Esc)), None);
        assert!(model.choices.is_none());
    }

    #[test]
    fn a_fixed_list_runs_the_command_it_completes() {
        for (command, expected) in [
            (
                "/effort",
                Action::SetEffort {
                    session_id: "a".into(),
                    effort: ReasoningEffort::Minimal,
                },
            ),
            (
                "/mode",
                Action::SetMode {
                    session_id: "a".into(),
                    mode: "plangoal".into(),
                },
            ),
            (
                "/plan",
                Action::SetPlanMode {
                    session_id: "a".into(),
                    active: false,
                },
            ),
        ] {
            let mut model = with_sessions(&[("a", "idle")]);
            assert_eq!(type_line(&mut model, command), None);
            model.on_key(key(KeyCode::Down));
            assert_eq!(model.on_key(key(KeyCode::Enter)), Some(expected));
        }
    }

    /// `questionTest`: a question that arrives meanwhile cannot take the Enter
    /// meant for the list.
    #[test]
    fn a_question_leaves_the_keys_on_the_open_list() {
        for permission in [false, true] {
            let mut model = with_sessions(&[("a", "running")]);
            assert_eq!(type_line(&mut model, "/plan"), None);
            ask(&mut model, permission);
            assert_eq!(model.focus, Focus::Choices);
            assert_eq!(
                model.on_key(key(KeyCode::Enter)),
                Some(Action::SetPlanMode {
                    session_id: "a".into(),
                    active: true,
                })
            );
            assert_eq!(model.questions.len(), 1);
            assert_eq!(model.focus, Focus::Input);
        }
    }

    /// `tabTest`
    #[test]
    fn tab_moves_between_the_list_the_question_and_the_composer() {
        let mut model = with_sessions(&[("a", "running"), ("b", "idle")]);
        assert_eq!(type_line(&mut model, "/plan"), None);
        ask(&mut model, false);
        model.on_key(key(KeyCode::Tab));
        assert_eq!(model.focus, Focus::Question);
        assert!(matches!(
            model.on_key(key(KeyCode::Enter)),
            Some(Action::Answer { .. })
        ));
        assert_eq!(model.focus, Focus::Choices);
        model.on_key(key(KeyCode::Tab));
        assert_eq!(model.focus, Focus::Input);
        model.on_key(key(KeyCode::Tab));
        assert_eq!(model.focus, Focus::Choices);
        // Another Session: the list would act on the wrong one.
        model.select("b");
        assert!(model.choices.is_none());
        assert_eq!(model.focus, Focus::Input);
    }

    #[test]
    fn a_second_list_does_not_replace_the_open_one() {
        let mut model = with_sessions(&[("a", "idle")]);
        assert_eq!(type_line(&mut model, "/plan"), None);
        model.on_key(key(KeyCode::Tab));
        assert_eq!(type_line(&mut model, "/effort"), None);
        assert_eq!(
            model.choices.as_ref().map(|list| list.kind),
            Some(ListKind::Plan)
        );
    }

    #[test]
    fn every_suggested_command_is_known() {
        for (name, arguments, _) in COMMANDS {
            let mut model = with_sessions(&[("a", "idle")]);
            let arguments = match arguments {
                "" | "[provider]" | "[id]" => "",
                "[level]" => "high",
                "[list|test|login|logout]" => "list",
                "[interactive|plangoal]" => "plangoal",
                "[on|off]" => "on",
                "[tool|output|thought <mode>]" => "tool full",
                _ => "x",
            };
            model.command(&format!("{name} {arguments}"));
            let notice = model.notice.unwrap_or_default();
            assert!(!notice.starts_with("Unknown"), "/{name}: {notice}");
        }
    }

    fn session(id: &str, status: &str) -> Value {
        json!({
            "id": id, "provider": "auto", "status": status, "nativeRef": format!("n-{id}"),
            "createdAt": "2026-12-19T00:00:00.000Z", "workspace": {"path": "/w"},
            "model": null, "fastMode": false, "reasoningEffort": null,
            "capabilities": {
                "supportsNativePlanMode": false, "supportsMidSessionModelSwitch": true,
                "supportsPerToolDisable": true, "supportsCustomToolApi": true,
                "supportsPermissionCallback": false, "nativeSessionStoreVerified": true
            }
        })
    }

    fn with_sessions(statuses: &[(&str, &str)]) -> Model {
        let mut model = Model::new("/w".into(), VisibilitySettings::default());
        let sessions: Vec<Value> = statuses.iter().map(|(id, s)| session(id, s)).collect();
        model.apply_event("sessions", &json!({ "sessions": sessions }));
        model
    }

    fn wf_run(
        id: &str,
        name: &str,
        status: &str,
        agents: usize,
    ) -> crate::workflow::WorkflowRunView {
        crate::workflow::WorkflowRunView {
            id: id.to_string(),
            name: name.to_string(),
            status: status.to_string(),
            agents: (0..agents)
                .map(|seq| crate::workflow::WorkflowAgentView {
                    seq,
                    phase: Some("scan".to_string()),
                    label: None,
                    prompt: format!("task {seq}"),
                    status: "running".to_string(),
                    attempts: 1,
                    result: None,
                    error: None,
                    tool_calls: Vec::new(),
                    model: None,
                })
                .collect(),
            outcome: None,
            phases: vec!["scan".to_string()],
        }
    }

    fn with_workflows() -> Model {
        let mut model = with_sessions(&[("a", "idle")]);
        model.set_workflow_runs(vec![wf_run("r1", "triage", "running", 3)]);
        type_line(&mut model, "/workflows");
        model
    }

    #[test]
    fn workflows_command_opens_the_panel_and_esc_closes() {
        let mut model = with_workflows();
        assert!(model.workflows.open);
        assert_eq!(model.workflows.runs[0].name, "triage");
        model.on_key(key(KeyCode::Esc));
        assert!(!model.workflows.open);
    }

    #[test]
    fn p_on_a_run_emits_pause_for_the_selected_run() {
        let mut model = with_workflows();
        assert_eq!(
            model.on_key(key(KeyCode::Char('p'))),
            Some(Action::WorkflowPause("r1".to_string()))
        );
    }

    #[test]
    fn x_on_run_level_stops_the_run_x_on_agent_level_stops_the_agent() {
        let mut model = with_workflows();
        assert_eq!(
            model.on_key(key(KeyCode::Char('x'))),
            Some(Action::WorkflowStopRun("r1".to_string())),
            "run focus stops the whole run"
        );
        // Drill: run -> phases -> agents
        model.on_key(key(KeyCode::Enter));
        model.on_key(key(KeyCode::Enter));
        assert_eq!(
            model.on_key(key(KeyCode::Char('x'))),
            Some(Action::WorkflowStopAgent("r1".to_string(), 0)),
            "agent focus stops the selected agent"
        );
    }

    #[test]
    fn r_restarts_the_selected_agent() {
        let mut model = with_workflows();
        model.on_key(key(KeyCode::Enter));
        model.on_key(key(KeyCode::Enter));
        model.on_key(key(KeyCode::Down));
        assert_eq!(
            model.on_key(key(KeyCode::Char('r'))),
            Some(Action::WorkflowRestartAgent("r1".to_string(), 1))
        );
    }

    #[test]
    fn s_saves_the_run_script() {
        let mut model = with_workflows();
        assert_eq!(
            model.on_key(key(KeyCode::Char('s'))),
            Some(Action::WorkflowSave("r1".to_string()))
        );
    }

    #[test]
    fn esc_backs_out_one_level_at_a_time() {
        let mut model = with_workflows();
        model.on_key(key(KeyCode::Enter));
        assert_eq!(model.workflows.level, WfLevel::Phases);
        model.on_key(key(KeyCode::Enter));
        assert_eq!(model.workflows.level, WfLevel::Agents);
        model.on_key(key(KeyCode::Enter));
        assert_eq!(model.workflows.level, WfLevel::Detail);
        model.on_key(key(KeyCode::Esc));
        assert_eq!(model.workflows.level, WfLevel::Agents);
        model.on_key(key(KeyCode::Esc));
        assert_eq!(model.workflows.level, WfLevel::Phases);
        model.on_key(key(KeyCode::Esc));
        assert_eq!(model.workflows.level, WfLevel::Runs);
        model.on_key(key(KeyCode::Esc));
        assert!(!model.workflows.open);
    }

    #[test]
    fn filter_cycles_and_clamps_the_selection() {
        let mut model = with_workflows();
        model.on_key(key(KeyCode::Enter));
        model.on_key(key(KeyCode::Enter));
        assert_eq!(model.workflows.agents().len(), 3);
        model.on_key(key(KeyCode::Char('f')));
        assert_eq!(model.workflows.filter, 1);
        // "running" filter keeps all three; cycle to "queued" keeps none.
        assert_eq!(model.workflows.agents().len(), 3);
        model.on_key(key(KeyCode::Char('f')));
        assert_eq!(model.workflows.agents().len(), 0);
    }

    #[test]
    fn refresh_gate_watches_open_pane_or_active_run() {
        let mut model = with_sessions(&[("a", "idle")]);
        assert!(!model.watching_workflows());
        model.workflows.open = true;
        assert!(model.watching_workflows());
        model.workflows.open = false;
        for status in ["running", "paused", "done"] {
            model.set_workflow_runs(vec![wf_run("r1", "triage", status, 1)]);
            assert_eq!(model.watching_workflows(), status != "done");
        }
    }

    #[test]
    fn progress_line_shows_only_active_runs() {
        let mut model = with_sessions(&[("a", "idle")]);
        assert!(model.workflow_progress().is_none());
        model.set_workflow_runs(vec![wf_run("r1", "triage", "done", 1)]);
        assert!(model.workflow_progress().is_none());
        model.set_workflow_runs(vec![wf_run("r1", "triage", "running", 2)]);
        let (progress, name) = model.workflow_progress().unwrap();
        assert_eq!(name, "triage");
        assert_eq!(progress, "running · 0/2 agents");
    }

    #[test]
    fn prompt_is_sent_to_the_focused_session_and_recorded() {
        let mut model = with_sessions(&[("a", "idle"), ("b", "idle")]);
        let Some(Action::Send {
            session_id,
            input_id,
            text,
        }) = type_line(&mut model, "hello")
        else {
            panic!("not sent");
        };
        assert_eq!((session_id.as_str(), text.as_str()), ("a", "hello"));
        assert_eq!(model.pending().count(), 1);
        for _ in 0..2 {
            model.apply_event(
                "input.delivered",
                &json!({"sessionId": "a", "ids": [input_id]}),
            );
        }
        assert_eq!(model.pending().count(), 0);
        assert_eq!(model.transcript("n-a").len(), 1);
        assert_eq!(model.transcript("n-a")[0].kind, EntryKind::Prompt);
        assert_eq!(model.input, "");
    }

    #[test]
    fn escape_interrupts_only_when_nothing_else_wants_it() {
        let escape = |model: &mut Model| model.on_key(key(KeyCode::Esc));
        let interrupt = Some(Action::Interrupt("a".into()));

        let mut model = with_sessions(&[("a", "idle")]);
        type_draft(&mut model, "draft");
        assert_eq!(escape(&mut model), None, "nothing runs");
        assert_eq!(model.input, "draft");

        for status in ["running", "waitingForInput"] {
            let mut model = with_sessions(&[("a", status)]);
            assert_eq!(escape(&mut model), interrupt);
            type_draft(&mut model, "draft");
            assert_eq!(escape(&mut model), interrupt);
            assert_eq!(model.input, "draft");
        }

        let mut model = with_sessions(&[("a", "running")]);
        type_draft(&mut model, "/he");
        assert_ne!(model.suggestions(), []);
        assert_eq!(escape(&mut model), None, "closes the suggestions first");
        assert_eq!(model.suggestions(), []);
        assert_eq!(escape(&mut model), interrupt);

        let mut model = with_sessions(&[("a", "running")]);
        model.command("workflows");
        assert_eq!(model.focus, Focus::Workflows);
        assert_eq!(escape(&mut model), None);
        assert_eq!(escape(&mut model), interrupt, "the panel is closed now");

        let mut model = with_sessions(&[("a", "running")]);
        model.apply_event(
            "tool.question",
            &json!({
                "requestId": "q", "sessionId": "a", "sessionRef": "n-a", "question": "Go on?",
                "options": [], "browserUrl": "http://localhost:1/q"
            }),
        );
        assert_eq!(model.focus, Focus::Question);
        assert_eq!(escape(&mut model), None);
        assert_eq!(model.focus, Focus::Question);
        model.on_key(key(KeyCode::Tab));
        assert_eq!(model.focus, Focus::Input);
        assert_eq!(escape(&mut model), interrupt);
    }

    #[test]
    fn returned_inputs_go_before_the_draft_and_out_of_the_queue() {
        let mut model = with_sessions(&[("a", "running"), ("b", "running")]);
        let mut send = |text: &str| {
            model.on_paste(text);
            match model.on_key(key(KeyCode::Enter)) {
                Some(Action::Send { input_id, .. }) => input_id,
                other => panic!("{other:?}"),
            }
        };
        let ids = ["one", "two\nlines", "three"].map(&mut send);
        assert!(model.pending().all(|input| input.queued));
        type_draft(&mut model, "draft");
        // The order of the ids does not matter, only that of the inputs.
        let returned = json!({"sessionId": "a", "ids": [ids[2], ids[0], ids[1]]});
        model.apply_event("input.returned", &returned);
        assert_eq!(model.input, "one\ntwo\nlines\nthree\ndraft");
        assert_eq!(model.pending().count(), 0);
        model.apply_event("input.returned", &returned);
        model.apply_event("input.delivered", &returned);
        assert_eq!(model.input, "one\ntwo\nlines\nthree\ndraft");
        assert_eq!(model.transcript("n-a").len(), 0);
    }

    #[test]
    fn a_prompt_without_a_session_stays_in_the_composer() {
        let mut model = Model::new("/w".into(), crate::types::VisibilitySettings::default());
        assert_eq!(type_line(&mut model, "hello"), None);
        assert_eq!(model.input, "hello");
        assert!(model.notice.is_some());
    }

    #[test]
    fn tab_cycles_focus_through_open_surfaces() {
        let mut model = with_sessions(&[("a", "idle")]);
        assert_eq!(model.focus, Focus::Input);
        // Only the input exists: Tab stays on it.
        model.on_key(key(KeyCode::Tab));
        assert_eq!(model.focus, Focus::Input);
        // Opening the panel adds a surface; opening steals focus.
        model.command("workflows");
        assert_eq!(model.focus, Focus::Workflows);
        model.on_key(key(KeyCode::Tab));
        assert_eq!(model.focus, Focus::Input);
        model.on_key(key(KeyCode::Tab));
        assert_eq!(model.focus, Focus::Workflows);
        // Input keys reach the input line even while the panel is open:
        // the panel does not block typing (owner e11211).
        model.on_key(key(KeyCode::Tab));
        assert_eq!(model.focus, Focus::Input);
        model.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()));
        assert_eq!(model.input, "x");
        // Closing the panel drops its surface.
        model.focus = Focus::Workflows;
        model.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        assert!(!model.workflows.open);
        assert_eq!(model.focus, Focus::Input);
    }

    /// Tab and both forms of Shift+Tab: legacy and keyboard protocol.
    const SWITCH_KEYS: [(KeyCode, KeyModifiers); 3] = [
        (KeyCode::Tab, KeyModifiers::NONE),
        (KeyCode::BackTab, KeyModifiers::SHIFT),
        (KeyCode::Tab, KeyModifiers::SHIFT),
    ];

    fn switches(model: &mut Model) -> [Option<Action>; 3] {
        SWITCH_KEYS.map(|(code, modifiers)| model.on_key(KeyEvent::new(code, modifiers)))
    }

    #[test]
    fn tab_switches_the_mode_and_shift_tab_the_effort_when_nothing_is_open() {
        for status in ["idle", "running"] {
            let mut model = with_sessions(&[("a", status)]);
            type_draft(&mut model, "half a message");
            let effort = Some(Action::CycleEffort("a".into()));
            assert_eq!(
                switches(&mut model),
                [Some(Action::CycleMode("a".into())), effort.clone(), effort]
            );
            assert_eq!(model.input, "half a message");
            assert_eq!(model.focus, Focus::Input);
        }
        let mut model = with_sessions(&[]);
        assert_eq!(switches(&mut model), [None, None, None]);
        assert_eq!(model.notice.as_deref(), Some("No Session selected"));
    }

    #[test]
    fn tab_does_not_switch_with_suggestions_or_an_open_surface() {
        let mut model = with_sessions(&[("a", "idle")]);
        type_draft(&mut model, "/mo");
        for (code, modifiers) in &SWITCH_KEYS[1..] {
            assert_eq!(model.on_key(KeyEvent::new(*code, *modifiers)), None);
        }
        assert_eq!(model.input, "/mo");
        assert_eq!(model.on_key(key(KeyCode::Tab)), None);
        assert_eq!(model.input, "/mode ");

        for surface in ["question", "permission", "workflows", "list", "login"] {
            let mut model = with_sessions(&[("a", "idle")]);
            type_draft(&mut model, "draft");
            match surface {
                "question" => ask(&mut model, false),
                "permission" => ask(&mut model, true),
                "workflows" => {
                    model.command("workflows");
                }
                "list" => {
                    model.command("effort");
                }
                _ => {
                    model.command("login");
                }
            }
            // Open counts also with the keys in the composer.
            for focus in [model.focus, Focus::Input] {
                model.focus = focus;
                assert_eq!(switches(&mut model), [None, None, None], "{surface}");
            }
            assert_eq!(model.input, "draft", "{surface}");
        }
    }

    #[test]
    fn a_shifted_tab_moves_the_focus_back() {
        for (code, modifiers) in &SWITCH_KEYS[1..] {
            let mut model = with_sessions(&[("a", "idle")]);
            model.command("workflows");
            ask(&mut model, false);
            model.focus = Focus::Input;
            model.on_key(KeyEvent::new(*code, *modifiers));
            assert_eq!(model.focus, Focus::Question);
        }
    }

    #[test]
    fn question_focus_returns_to_input_after_the_answer() {
        let mut model = with_sessions(&[("a", "running")]);
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q1", "sessionRef": "n-a", "question": "pick?", "options": ["yes"]}),
        );
        assert_eq!(model.focus, Focus::Question);
        model.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()));
        assert!(model.questions.is_empty(), "question answered");
        assert_eq!(model.focus, Focus::Input);
    }

    #[test]
    fn stream_deltas_of_one_category_join_one_entry() {
        let mut model = with_sessions(&[("a", "running")]);
        for text in ["hel", "lo"] {
            model.apply_event(
                "stream",
                &json!({"sessionRef": "n-a", "category": "userOutput", "text": text}),
            );
        }
        model.apply_event(
            "stream",
            &json!({"sessionRef": "n-a", "category": "toolCall", "text": "bash"}),
        );
        let entries = model.transcript("n-a");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].text, "hello");
    }

    #[test]
    fn transcript_drops_oldest_entries_past_the_byte_cap() {
        let mut model = with_sessions(&[("a", "idle")]);
        let chunk = "x".repeat(MAX_TRANSCRIPT_BYTES / 2 + 1);
        for category in ["userOutput", "toolCall", "userOutput"] {
            model.apply_event(
                "stream",
                &json!({"sessionRef": "n-a", "category": category, "text": chunk}),
            );
        }
        assert_eq!(model.transcript("n-a").len(), 1);
    }

    #[test]
    fn question_answers_with_the_highlighted_option_or_typed_text() {
        let mut model = with_sessions(&[("a", "waitingForInput")]);
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q1", "sessionId": "a", "sessionRef": "n-a",
                    "question": "Pick", "options": ["x", "y"]}),
        );
        model.on_key(key(KeyCode::Down));
        assert_eq!(
            model.on_key(key(KeyCode::Enter)),
            Some(Action::Answer {
                request_id: "q1".into(),
                answer: "y".into()
            })
        );
        assert_eq!(model.questions, []);

        model.apply_event(
            "tool.question",
            &json!({"requestId": "q2", "sessionRef": "n-a", "question": "Why?"}),
        );
        assert_eq!(
            model.on_key(key(KeyCode::Enter)),
            None,
            "empty free-text answer"
        );
        assert_eq!(
            type_line(&mut model, "because"),
            Some(Action::Answer {
                request_id: "q2".into(),
                answer: "because".into()
            })
        );
    }

    #[test]
    fn digit_selects_the_corresponding_question_option() {
        let mut model = with_sessions(&[("a", "waitingForInput")]);
        model.apply_event(
            "tool.question",
            &json!({
                "requestId": "q1", "sessionRef": "n-a", "question": "Pick", "options": ["x", "y"]
            }),
        );
        let answer = model
            .on_key(key(KeyCode::Char('2')))
            .or_else(|| model.on_key(key(KeyCode::Enter)));
        assert_eq!(
            answer,
            Some(Action::Answer {
                request_id: "q1".into(),
                answer: "y".into()
            })
        );
    }

    #[test]
    fn cancelled_question_closes_and_replayed_question_is_not_duplicated() {
        let mut model = with_sessions(&[("a", "waitingForInput")]);
        let question = json!({"requestId": "q1", "sessionRef": "n-a", "question": "?"});
        model.apply_event("tool.question", &question);
        model.apply_event("tool.question", &question);
        assert_eq!(model.questions.len(), 1);
        model.apply_event("tool.question.cancelled", &json!({"requestId": "q1"}));
        assert_eq!(model.questions, []);
    }

    #[test]
    fn browser_answered_question_closes_and_cards_feed_browse() {
        let mut model = with_sessions(&[("a", "waitingForInput")]);
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q1", "sessionRef": "n-a", "question": "?"}),
        );
        model.apply_event("tool.question.answered", &json!({"requestId": "q1"}));
        assert_eq!(model.questions, []);
        assert_eq!(type_line(&mut model, "/browse"), None);
        assert!(model.notice.as_deref().unwrap().contains("No card"));
        model.apply_event(
            "tool.html",
            &json!({"sessionRef": "n-a", "blocks": [], "browserUrl": "http://127.0.0.1:1/t/card/n-a"}),
        );
        assert_eq!(
            type_line(&mut model, "/browse"),
            Some(Action::Browse("http://127.0.0.1:1/t/card/n-a".into()))
        );
    }

    /// The second press of `tests/formal/quit_ctrl_c.qnt`'s `ctrlCAgain`.
    fn quits_on_the_second_press(model: &mut Model) {
        assert!(!model.quit, "the first press never quits");
        assert!(model.quit_armed.is_some());
        assert_eq!(model.on_key(ctrl('c')), None);
        assert!(model.quit);
    }

    #[test]
    fn two_presses_quit_an_idle_session() {
        let mut model = with_sessions(&[("a", "idle")]);
        type_draft(&mut model, "draft");
        assert_eq!(model.on_key(ctrl('c')), None);
        assert_eq!(model.input, "");
        quits_on_the_second_press(&mut model);
    }

    #[test]
    fn time_another_key_or_a_paste_disarms_the_quit() {
        let mut model = with_sessions(&[("a", "idle")]);
        model.on_key(ctrl('c'));
        assert!(!model.expire_quit(Instant::now()), "still within 2 s");
        assert!(model.expire_quit(Instant::now() + QUIT_WINDOW));
        for disarm in [
            (|model| {
                model.on_key(key(KeyCode::Char('x')));
            }) as fn(&mut Model),
            |model| {
                model.on_key(key(KeyCode::Up));
            },
            |model| {
                model.on_paste("pasted");
            },
            // Too late, and no tick has run since.
            |model| model.quit_armed = Some(Instant::now()),
        ] {
            model.on_key(ctrl('c'));
            disarm(&mut model);
            assert_eq!(model.on_key(ctrl('c')), None);
            assert!(!model.quit);
            assert_eq!(model.input, "", "a first press again");
            model.expire_quit(Instant::now() + QUIT_WINDOW);
        }
        model.on_key(ctrl('c'));
        quits_on_the_second_press(&mut model);
    }

    #[test]
    fn the_first_press_during_a_turn_interrupts_and_keeps_the_draft() {
        for status in ["running", "waitingForInput"] {
            let mut model = with_sessions(&[("a", status)]);
            type_draft(&mut model, "draft");
            assert_eq!(model.on_key(ctrl('c')), Some(Action::Interrupt("a".into())));
            assert_eq!(model.input, "draft");
            quits_on_the_second_press(&mut model);
        }
    }

    #[test]
    fn a_prompt_on_its_way_is_interrupted_like_a_running_turn() {
        let mut model = with_sessions(&[("a", "idle")]);
        assert_send(type_line(&mut model, "go"), "go");
        type_draft(&mut model, "next");
        assert_eq!(model.on_key(ctrl('c')), Some(Action::Interrupt("a".into())));
        assert_eq!(model.input, "next");
        quits_on_the_second_press(&mut model);
    }

    #[test]
    fn an_interrupt_returns_the_queued_input_to_the_composer() {
        let mut model = with_sessions(&[("a", "running")]);
        type_line(&mut model, "more");
        model.on_key(ctrl('c'));
        let ids: Vec<_> = model.pending().map(|input| input.id.clone()).collect();
        model.apply_event("input.returned", &json!({"ids": ids}));
        model.apply_event("sessions", &json!({"sessions": [session("a", "idle")]}));
        assert_eq!(model.input, "more");
        model.expire_quit(Instant::now() + QUIT_WINDOW);
        assert_eq!(model.on_key(ctrl('c')), None);
        assert_eq!(model.input, "");
    }

    #[test]
    fn ctrl_d_on_an_empty_message_quits_at_once() {
        for status in ["idle", "running"] {
            let mut model = with_sessions(&[("a", status)]);
            type_draft(&mut model, "x");
            model.on_key(ctrl('d'));
            assert!(!model.quit);
            model.on_key(key(KeyCode::Backspace));
            model.on_key(ctrl('d'));
            assert!(model.quit, "{status}");
        }
    }

    #[test]
    fn ctrl_c_interrupts_only_a_live_turn() {
        let mut model = with_sessions(&[("a", "running")]);
        assert_eq!(model.on_key(ctrl('c')), Some(Action::Interrupt("a".into())));
        let mut idle = with_sessions(&[("a", "idle")]);
        idle.input = "draft".into();
        assert_eq!(idle.on_key(ctrl('c')), None);
        assert_eq!(idle.input, "");
    }

    #[test]
    fn a_question_mark_opens_the_help_only_in_an_empty_message() {
        let mark = KeyCode::Char('?');
        let cards = |model: &Model| {
            let entries = model.transcript(model.current().map_or("", |s| &s.native_ref));
            assert!(entries.iter().all(|entry| entry.text == HELP));
            entries.len()
        };
        for shift in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            let mut model = with_sessions(&[("a", "running")]);
            model.scroll = Some(1);
            assert_eq!(model.on_key(KeyEvent::new(mark, shift)), None);
            assert_eq!((cards(&model), model.scroll), (1, None));
            assert_eq!(model.input, "");
            // Unlike `/help`, it was never typed, so Up does not recall it.
            model.on_key(key(KeyCode::Up));
            assert_eq!(model.input, "");
            let mut typed = with_sessions(&[("a", "running")]);
            typed.on_paste("/help");
            typed.on_key(key(KeyCode::Enter));
            assert_eq!(cards(&typed), 1);
        }
        // Before the first Session, and next to an open panel.
        let mut model = Model::new("/w".into(), VisibilitySettings::default());
        model.on_key(key(mark));
        assert_eq!(cards(&model), 1);
        let mut model = with_sessions(&[("a", "idle")]);
        model.workflows.open = true;
        model.focus = Focus::Workflows;
        assert!(!model.can_open_help());
        model.on_key(key(mark));
        assert_eq!(cards(&model), 0);
        model.on_key(key(KeyCode::Tab));
        model.on_key(key(mark));
        assert_eq!(cards(&model), 1);

        // Text stays text.
        let mut model = with_sessions(&[("a", "idle")]);
        model.on_paste("?");
        model.on_key(key(mark));
        assert_eq!(model.input, "??");
        model.input = "why".into();
        model.on_key(key(mark));
        assert_eq!(model.input, "why?");
        model.input = " ".into();
        model.on_key(key(mark));
        assert_eq!(model.input, " ?");
        model.input.clear();
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n-a", "question": "Why?"}),
        );
        assert_eq!(model.focus, Focus::Question);
        assert!(!model.can_open_help());
        model.on_key(key(mark));
        model.on_key(key(mark));
        assert_eq!(model.question_answer, "??");
        assert_eq!(cards(&model), 0);
    }

    #[test]
    fn enter_runs_the_highlighted_command_or_completes_it() {
        let run = |typed: &str, downs: usize| {
            let mut model = with_sessions(&[("a", "idle")]);
            model.on_paste(typed);
            for _ in 0..downs {
                model.on_key(key(KeyCode::Down));
            }
            let action = model.on_key(key(KeyCode::Enter));
            (action, model)
        };
        let (action, model) = run("/wor", 0);
        assert_eq!(action, None);
        assert!(model.workflows.open);
        assert_eq!(model.input, "");
        // `/quit` follows `/plan on|off` in the list.
        assert!(run("/", 15).1.quit);
        // An optional argument does not keep a command from running.
        assert!(matches!(
            run("/ne", 0).0,
            Some(Action::CreateSession { .. })
        ));
        // Without its argument a command opens the list of them.
        for (typed, downs, kind) in [
            ("/mo", 1, ListKind::Model),
            ("/model", 0, ListKind::Model),
            ("/effort", 0, ListKind::Effort),
            ("/mo", 0, ListKind::Mode),
            ("/pl", 0, ListKind::Plan),
            ("/sh", 0, ListKind::Show),
        ] {
            let (_, model) = run(typed, downs);
            assert_eq!(model.choices.as_ref().map(|list| list.kind), Some(kind));
            assert_eq!(model.focus, Focus::Choices);
            assert_eq!(model.input, "");
            assert_eq!(model.notice, None);
        }
        // The typed argument counts, wherever the cursor is.
        let mut model = with_sessions(&[("a", "idle")]);
        model.on_paste("/model m");
        for _ in 0..3 {
            model.on_key(key(KeyCode::Left));
        }
        assert!(matches!(
            model.on_key(key(KeyCode::Enter)),
            Some(Action::SetModel { .. })
        ));
        // A closed list leaves the text as it is.
        let mut model = with_sessions(&[("a", "idle")]);
        model.on_paste("/wor");
        model.on_key(key(KeyCode::Esc));
        model.on_key(key(KeyCode::Enter));
        assert!(!model.workflows.open);
    }

    #[test]
    fn commands_map_to_actions_and_reject_bad_arguments() {
        let mut model = with_sessions(&[("a", "idle")]);
        assert_eq!(
            type_line(&mut model, "/effort high"),
            Some(Action::SetEffort {
                session_id: "a".into(),
                effort: ReasoningEffort::High
            })
        );
        assert_eq!(type_line(&mut model, "/effort extreme"), None);
        assert!(model.notice.as_deref().unwrap().contains("extreme"));
        assert_eq!(
            type_line(&mut model, "/plan on"),
            Some(Action::SetPlanMode {
                session_id: "a".into(),
                active: true
            })
        );
        assert_eq!(
            type_line(&mut model, "/show thought full"),
            Some(Action::SetVisibility(
                VisibilityCategory::Thought,
                VisibilityMode::Full
            ))
        );
        assert_eq!(model.visibility.thought, VisibilityMode::Full);
        assert_eq!(
            type_line(&mut model, "/new"),
            Some(Action::CreateSession {
                provider: "auto".into(),
                workspace: "/w".into()
            })
        );
        assert_eq!(type_line(&mut model, "/bogus"), None);
        type_line(&mut model, "/quit");
        assert!(model.quit);
    }

    #[test]
    fn prompt_without_a_session_explains_how_to_create_one() {
        let mut model = Model::new("/w".into(), VisibilitySettings::default());
        assert_eq!(type_line(&mut model, "hi"), None);
        assert!(model.notice.as_deref().unwrap().contains("/new"));
    }

    #[test]
    fn selection_follows_the_session_id_across_list_updates() {
        let mut model = with_sessions(&[("a", "idle"), ("b", "idle")]);
        model.select("c");
        let sessions = vec![
            session("a", "idle"),
            session("b", "idle"),
            session("c", "idle"),
        ];
        model.apply_event("sessions", &json!({ "sessions": sessions }));
        assert_eq!(model.current().unwrap().id, "c");
        let reordered = vec![session("c", "idle"), session("a", "idle")];
        model.apply_event("sessions", &json!({ "sessions": reordered }));
        assert_eq!(model.current().unwrap().id, "c");
    }

    #[test]
    fn plan_card_marks_the_chosen_option() {
        let mut model = with_sessions(&[("a", "idle")]);
        model.apply_event(
            "tool.plan",
            &json!({"sessionRef": "n-a", "title": "T", "html": "<p>Do &amp; test</p>",
                    "options": ["a","b","c","d","e"], "choice": 2}),
        );
        let text = &model.transcript("n-a")[0].text;
        assert!(text.contains("Do & test"), "{text}");
        assert!(text.contains("> 2. b"), "{text}");
    }

    #[test]
    fn html_to_text_breaks_blocks_and_decodes_entities() {
        assert_eq!(
            html_to_text("<h1>Title</h1><p>a &lt;b&gt;</p><ul><li>one</li><li>two</li></ul>"),
            "Title\na <b>\none\ntwo"
        );
    }
}
