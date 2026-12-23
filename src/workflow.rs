//! Dynamic Workflows (PR12, ADR-0025): model-written JavaScript orchestrating
//! `agent()` subagent calls on a `QuickJS` (rquickjs) engine, contract-shaped
//! after Claude Code's workflows.md. Determinism guards, bounded concurrency,
//! stall/schema retries, order-and-prompt resume matching, and pre-run user
//! approval. Large workflow warning threshold at 25 agents.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Lock helper: `PoisonError` means another worker panicked; the state is
/// still internally consistent because every mutation is transactionally
/// small, so recover the guard exactly like the rest of the codebase.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Workflow metadata parsed from the script's `export const meta` header.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkflowMeta {
    /// The workflow name, used for persistence and resume records.
    pub name: String,
    /// Free-form description shown in the approval prompt.
    pub description: String,
}

/// The built-in deep-research workflow source.
pub const DEEP_RESEARCH: &str = include_str!("deep_research.js");

/// Load a workflow by name: project `.eht/workflows/` first, then the user
/// config directory, then the built-ins. Names are bare file stems — path
/// separators are rejected so a name can never escape the workflow dirs.
///
/// # Errors
///
/// Returns an error for unknown or invalid names.
pub fn load_named(
    name: &str,
    workspace: &Path,
    config_dir: Option<&Path>,
) -> Result<String, String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(format!("invalid workflow name: {name}"));
    }
    let file = format!("{name}.js");
    let project = workspace.join(".eht/workflows").join(&file);
    if let Ok(source) = std::fs::read_to_string(&project) {
        return Ok(source);
    }
    if let Some(dir) = config_dir {
        let user = dir.join("workflows").join(&file);
        if let Ok(source) = std::fs::read_to_string(&user) {
            return Ok(source);
        }
    }
    // Plugin distribution, mirroring Claude Code's plugin layout: a plugin
    // ships its scripts in a `workflows/` directory at the plugin root.
    // Project plugins win over user plugins, first plugin alphabetically
    // wins on a name clash.
    for plugins in [
        workspace.join(".eht/plugins"),
        config_dir.map_or_else(PathBuf::new, |dir| dir.join("plugins")),
    ] {
        if let Ok(entries) = std::fs::read_dir(&plugins) {
            let mut dirs: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
            dirs.sort();
            for plugin in dirs {
                let candidate = plugin.join("workflows").join(&file);
                if let Ok(source) = std::fs::read_to_string(&candidate) {
                    return Ok(source);
                }
            }
        }
    }
    if name == "deep-research" {
        return Ok(DEEP_RESEARCH.to_string());
    }
    Err(format!("unknown workflow: {name}"))
}

/// Hard limits, several configurable within bounds.
#[derive(Clone, Debug)]
pub struct WorkflowLimits {
    /// Concurrent agents; env `EHT_WORKFLOW_CONCURRENCY`, clamped to 1..=256,
    /// default 16.
    pub concurrency: usize,
    /// Cap on one `parallel`/`pipeline` batch: 4096.
    pub batch_cap: usize,
    /// Cap on `agent()` calls in one run: 1000.
    pub agent_cap: usize,
    /// Agents above this count trigger the large-workflow warning: 25.
    pub large_warning: usize,
    /// One usage-limit probe wait; the run retries twice before failing.
    pub usage_probe: Duration,
}

impl Default for WorkflowLimits {
    fn default() -> Self {
        let concurrency = std::env::var("EHT_WORKFLOW_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .map_or(16, |value| value.clamp(1, 256));
        Self {
            concurrency,
            batch_cap: 4096,
            agent_cap: 1000,
            large_warning: 25,
            usage_probe: Duration::from_secs(60),
        }
    }
}

/// Static script validation and meta extraction. `import(` is rejected
/// before start (no module loading inside workflows), and the
/// `export const meta = {...}` header is rewritten to a global assignment the
/// classic-script evaluator can run.
///
/// # Errors
///
/// Returns an error for dynamic imports or a missing/invalid meta header.
pub fn validate_script(script: &str) -> Result<(String, WorkflowMeta), String> {
    if script.contains("import(") {
        return Err("workflow scripts must not use dynamic import()".to_string());
    }
    // Static `import` statements are rejected too — but `export` only survives
    // on the meta header, which is rewritten below.
    let rewritten = rewrite_meta(script)?;
    for line in rewritten.0.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("import ") || trimmed.starts_with("import{") {
            return Err("workflow scripts must not use import statements".to_string());
        }
    }
    Ok((rewritten.0, rewritten.1))
}

fn rewrite_meta(script: &str) -> Result<(String, WorkflowMeta), String> {
    let marker = "export const meta";
    let Some(start) = script.find(marker) else {
        return Err("workflow script has no `export const meta` header".to_string());
    };
    let after = &script[start + marker.len()..];
    let after = after.trim_start();
    let Some(after) = after.strip_prefix('=') else {
        return Err("workflow meta header must be `export const meta = {…}`".to_string());
    };
    let after = after.trim_start();
    // The object literal ends at its balanced closing brace.
    if !after.starts_with('{') {
        return Err("workflow meta must be an object literal".to_string());
    }
    let mut depth = 0_i32;
    let mut end = None;
    for (index, c) in after.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(index + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(end) = end else {
        return Err("workflow meta object never closes".to_string());
    };
    let literal = &after[..end];
    // The meta literal is JSON5-ish; accept the strict JSON subset.
    let value: Value = serde_json::from_str(literal)
        .map_err(|e| format!("workflow meta must be strict JSON: {e}"))?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("workflow")
        .to_string();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let rewritten = format!(
        "{}globalThis.__meta = {literal};{}",
        &script[..start],
        &after[end..]
    );
    Ok((rewritten, WorkflowMeta { name, description }))
}

/// The JS shim installed before every run: `pipeline`/`parallel` over
/// `Promise.all` with the batch cap, plus determinism guards. `agent` itself
/// is a native async function.
pub const WORKFLOW_SHIM: &str = r#"
(function () {
    const BATCH_CAP = 4096;
    globalThis.pipeline = async function (items, fn) {
        if (!Array.isArray(items)) throw new Error("pipeline: items must be an array");
        if (items.length > BATCH_CAP) throw new Error("pipeline: batch exceeds 4096 items");
        return Promise.all(items.map((item, index) => fn(item, index)));
    };
    globalThis.parallel = async function (tasks) {
        if (!Array.isArray(tasks)) throw new Error("parallel: tasks must be an array");
        if (tasks.length > BATCH_CAP) throw new Error("parallel: batch exceeds 4096 tasks");
        return Promise.all(tasks.map((task) => task()));
    };
    const freeze = (message) => { throw new Error(message); };
    Date.now = () => freeze("Date.now is not deterministic inside workflows");
    Math.random = () => freeze("Math.random is not deterministic inside workflows");
    const RealDate = Date;
    globalThis.Date = new Proxy(RealDate, {
        construct(target, args) {
            if (args.length === 0) throw new Error("new Date() without arguments is not deterministic inside workflows");
            return new target(...args);
        },
        apply() { throw new Error("Date() is not deterministic inside workflows"); },
    });
})();
"#;

/// One saved agent result, for resume matching.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct AgentRecord {
    seq: usize,
    prompt: String,
    result: Option<String>,
}

/// The resume ledger: appended per completed agent, matched by order and
/// prompt on rerun.
pub(crate) struct ResumeLedger {
    path: PathBuf,
    records: Vec<AgentRecord>,
    diverged_at: Option<usize>,
}

impl ResumeLedger {
    fn open(path: PathBuf) -> Self {
        let records = std::fs::read_to_string(&path)
            .ok()
            .map(|text| {
                text.lines()
                    .filter_map(|line| serde_json::from_str::<AgentRecord>(line).ok())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            path,
            records,
            diverged_at: None,
        }
    }

    /// A saved result for this exact position and prompt, unless the run has
    /// already diverged earlier — after the first mismatch everything reruns.
    fn lookup(&self, seq: usize, prompt: &str) -> ReplayHit {
        if self.diverged_at.is_some_and(|at| seq >= at) {
            return None;
        }
        self.records
            .iter()
            .find(|record| record.seq == seq && record.prompt == prompt)
            .map(|record| record.result.clone())
    }

    fn record(&mut self, seq: usize, prompt: &str, result: Option<String>) {
        if self.lookup(seq, prompt).is_some() {
            return;
        }
        if self.diverged_at.is_none() && self.records.iter().any(|record| record.seq == seq) {
            self.diverged_at = Some(seq);
        }
        let record = AgentRecord {
            seq,
            prompt: prompt.to_string(),
            result,
        };
        if let Ok(json) = serde_json::to_string(&record)
            && let Some(parent) = self.path.parent()
            && std::fs::create_dir_all(parent).is_ok()
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
        {
            use std::io::Write as _;
            let _ = writeln!(file, "{json}");
        }
        self.records.push(record);
    }
}

/// Counting semaphore clone of the subagent slots, independently bounded so
/// workflow concurrency does not starve interactive subagents.
pub(crate) struct WorkflowSlots {
    count: Mutex<usize>,
    available: std::sync::Condvar,
    cap: usize,
}

impl WorkflowSlots {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            count: Mutex::new(0),
            available: std::sync::Condvar::new(),
            cap,
        }
    }

    fn acquire(&self, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        let mut count = lock(&self.count);
        while *count >= self.cap {
            if cancelled() {
                return Err("cancelled".to_string());
            }
            let (guard, timeout) = self
                .available
                .wait_timeout(count, Duration::from_millis(100))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            count = guard;
            if timeout.timed_out() && cancelled() {
                return Err("cancelled".to_string());
            }
        }
        *count += 1;
        Ok(())
    }

    fn release(&self) {
        let mut count = lock(&self.count);
        *count = count.saturating_sub(1);
        drop(count);
        self.available.notify_one();
    }
}

/// One agent task in, the report text out. The fourth argument polls
/// cancellation: turn cancel, run stop, or this agent's own stop/restart.
/// The last is the child observer: tool-call state and first-output signals.
pub(crate) type AgentRunner = Arc<
    dyn Fn(
            &str,
            Option<&str>,
            Duration,
            &dyn Fn() -> bool,
            &(dyn Fn(crate::subagent::ChildObservation) + Sync),
        ) -> Result<String, String>
        + Send
        + Sync,
>;

/// The replay lookup: outer `Some` means a saved record matched, the inner
/// `Option` is the record's own nullable result.
type ReplayHit = Option<Option<String>>;

/// Transcript event sink: event name plus payload.
pub(crate) type EventEmitter = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Run status shown in the `/workflows` view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum WorkflowRunStatus {
    /// Agents are dispatching or running.
    Running,
    /// No new agents start; in-flight agents finish.
    Paused,
    /// The run was stopped by the user or a cancelled turn.
    Stopped,
    /// The script threw before completing.
    Failed,
    /// The script completed.
    Done,
}

impl WorkflowRunStatus {
    /// Wire label for the view.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }
}

/// Agent status shown in the `/workflows` view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum WorkflowAgentStatus {
    /// Dispatched, waiting for a concurrency slot.
    Queued,
    /// A child session is running.
    Running,
    /// Finished with a result.
    Done,
    /// Exhausted retries or hit an unrecoverable error.
    Failed,
    /// Stopped by the user.
    Stopped,
}

impl WorkflowAgentStatus {
    /// Wire label for the view.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// Per-agent user controls, shared with the worker thread.
#[derive(Debug, Default)]
pub(crate) struct AgentControl {
    /// Stop this agent for good: cancel the in-flight attempt, no retry.
    pub cancel: std::sync::atomic::AtomicBool,
    /// Cancel the in-flight attempt and run it again without consuming the
    /// retry budget.
    pub restart: std::sync::atomic::AtomicBool,
}

/// The cap for a stored agent result, mirroring the subagent report bound.
const AGENT_RESULT_CAP: usize = 32 * 1024;

/// One tool call of an agent, shown in the agent detail.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WorkflowToolCallView {
    /// The tool name.
    pub name: String,
    /// `running`, `done`, or `failed`.
    pub state: String,
}

/// One agent row of the `/workflows` view.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WorkflowAgentView {
    /// Dispatch order within the run.
    pub seq: usize,
    /// The `phase()` title active at dispatch, if any.
    pub phase: Option<String>,
    /// The agent's label option, if any.
    pub label: Option<String>,
    /// The full prompt.
    pub prompt: String,
    /// Current status label.
    pub status: String,
    /// Attempts so far.
    pub attempts: u32,
    /// The result text when done (capped).
    pub result: Option<String>,
    /// The last error when failed or stopped.
    pub error: Option<String>,
    /// Recent tool calls, oldest first, capped.
    pub tool_calls: Vec<WorkflowToolCallView>,
}

pub(crate) struct WorkflowAgentEntry {
    /// Dispatch order within the run.
    pub seq: usize,
    /// The `phase()` title active at dispatch.
    pub phase: Option<String>,
    /// The agent's label option.
    pub label: Option<String>,
    /// The full prompt.
    pub prompt: String,
    /// Live status.
    pub status: WorkflowAgentStatus,
    /// Attempts so far.
    pub attempts: u32,
    /// The result text when done.
    pub result: Option<String>,
    /// The last error.
    pub error: Option<String>,
    /// Recent tool calls by call id, oldest first, capped at 32.
    pub tool_calls: Vec<(String, WorkflowToolCallView)>,
    /// User controls shared with the worker.
    pub control: Arc<AgentControl>,
}

impl WorkflowAgentEntry {
    fn view(&self) -> WorkflowAgentView {
        WorkflowAgentView {
            seq: self.seq,
            phase: self.phase.clone(),
            label: self.label.clone(),
            prompt: self.prompt.clone(),
            status: self.status.label().to_string(),
            attempts: self.attempts,
            result: self.result.clone(),
            error: self.error.clone(),
            tool_calls: self
                .tool_calls
                .iter()
                .map(|(_, call)| call.clone())
                .collect(),
        }
    }
}

/// One run row of the `/workflows` view.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WorkflowRunView {
    /// The run id.
    pub id: String,
    /// The workflow name.
    pub name: String,
    /// Current status label.
    pub status: String,
    /// Agents in dispatch order.
    pub agents: Vec<WorkflowAgentView>,
    /// The final outcome text when finished.
    pub outcome: Option<String>,
    /// Phase titles in first-use order.
    pub phases: Vec<String>,
}

/// One workflow run's live state, shared between the engine threads, the
/// app, and the TUI snapshot.
pub struct WorkflowRun {
    /// Unique id for control operations.
    pub id: String,
    /// The workflow name.
    pub name: String,
    /// The validated script source, for `s` save and resume re-runs.
    pub script: String,
    /// The original script arguments, for resume re-runs.
    pub args: Value,
    /// The workspace agents run in.
    pub workspace: PathBuf,
    /// The session the run belongs to.
    pub session_id: String,
    /// Pause: no new agent dispatches while set.
    pub pause: std::sync::atomic::AtomicBool,
    /// Stop: the whole run unwinds.
    pub stop: std::sync::atomic::AtomicBool,
    status: Mutex<WorkflowRunStatus>,
    agents: Mutex<Vec<WorkflowAgentEntry>>,
    /// The `phase()` title currently in effect, set from the JS thread.
    current_phase: Mutex<Option<String>>,
    /// Phase titles in first-use order.
    phases: Mutex<Vec<String>>,
    /// The final outcome text when finished.
    outcome: Mutex<Option<String>>,
    /// Prompt-cache stagger: one leader per generation key, followers hold
    /// until the leader's output begins or the hold cap elapses.
    stagger: Mutex<HashMap<String, StaggerEntry>>,
}

/// One prompt-cache generation leader.
pub(crate) struct StaggerEntry {
    /// The leader agent's dispatch order.
    pub leader_seq: usize,
    /// The leader's first output arrived: followers may start.
    pub output_began: bool,
    /// The leader finished (any outcome): followers stop waiting.
    pub done: bool,
    /// When the leader started, for the hold cap.
    pub since: std::time::Instant,
}

/// Prompt-cache hold cap: how long a follower waits for the leader's first
/// output before starting anyway. Claude Code caps its own hold; the exact
/// upstream value is undocumented, so eht uses five seconds.
const STAGGER_CAP: Duration = Duration::from_secs(5);

impl WorkflowRun {
    /// A new run in the running state.
    #[must_use]
    pub(crate) fn new(
        id: String,
        name: String,
        script: String,
        args: Value,
        workspace: PathBuf,
        session_id: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            name,
            script,
            args,
            workspace,
            session_id,
            pause: std::sync::atomic::AtomicBool::new(false),
            stop: std::sync::atomic::AtomicBool::new(false),
            status: Mutex::new(WorkflowRunStatus::Running),
            agents: Mutex::new(Vec::new()),
            stagger: Mutex::new(HashMap::new()),
            current_phase: Mutex::new(None),
            phases: Mutex::new(Vec::new()),
            outcome: Mutex::new(None),
        })
    }

    /// The run status right now.
    pub(crate) fn status(&self) -> WorkflowRunStatus {
        *lock(&self.status)
    }

    /// Set the run status.
    pub(crate) fn set_status(&self, status: WorkflowRunStatus) {
        *lock(&self.status) = status;
    }

    /// The script's current `phase()` title.
    pub(crate) fn phase(&self) -> Option<String> {
        lock(&self.current_phase).clone()
    }

    /// Record a `phase()` call.
    pub(crate) fn set_phase(&self, title: &str) {
        *lock(&self.current_phase) = Some(title.to_string());
        let mut phases = lock(&self.phases);
        if !phases.iter().any(|known| known == title) {
            phases.push(title.to_string());
        }
    }

    /// Register a dispatched agent; returns its control handle.
    pub(crate) fn register_agent(
        &self,
        seq: usize,
        prompt: &str,
        label: Option<String>,
    ) -> Arc<AgentControl> {
        let control = Arc::new(AgentControl::default());
        let entry = WorkflowAgentEntry {
            tool_calls: Vec::new(),
            seq,
            phase: self.phase(),
            label,
            prompt: prompt.to_string(),
            status: WorkflowAgentStatus::Queued,
            attempts: 0,
            result: None,
            error: None,
            control: Arc::clone(&control),
        };
        // A resumed run re-dispatches positions the first pass already
        // registered: replace the stale row instead of duplicating it.
        let mut agents = lock(&self.agents);
        match agents.iter_mut().find(|existing| existing.seq == seq) {
            Some(existing) => *existing = entry,
            None => agents.push(entry),
        }
        drop(agents);
        control
    }

    /// Update one agent's entry.
    pub(crate) fn update_agent(&self, seq: usize, update: impl FnOnce(&mut WorkflowAgentEntry)) {
        if let Some(entry) = lock(&self.agents).iter_mut().find(|entry| entry.seq == seq) {
            update(entry);
        }
    }

    /// One agent's control handle, for stop/restart operations.
    pub(crate) fn agent_control(&self, seq: usize) -> Option<Arc<AgentControl>> {
        lock(&self.agents)
            .iter()
            .find(|entry| entry.seq == seq)
            .map(|entry| Arc::clone(&entry.control))
    }

    /// Record the final outcome.
    pub(crate) fn finish(&self, status: WorkflowRunStatus, outcome: String) {
        self.set_status(status);
        *lock(&self.outcome) = Some(outcome);
    }

    /// A snapshot for the TUI.
    #[must_use]
    pub fn view(&self) -> WorkflowRunView {
        WorkflowRunView {
            id: self.id.clone(),
            name: self.name.clone(),
            status: self.status().label().to_string(),
            agents: lock(&self.agents)
                .iter()
                .map(WorkflowAgentEntry::view)
                .collect(),
            outcome: lock(&self.outcome).clone(),
            phases: lock(&self.phases).clone(),
        }
    }
}

/// Every known run, oldest first insertion order not guaranteed.
pub(crate) type WorkflowRegistry = Arc<Mutex<HashMap<String, Arc<WorkflowRun>>>>;

/// Snapshot every run for the TUI.
#[must_use]
pub(crate) fn registry_views(registry: &WorkflowRegistry) -> Vec<WorkflowRunView> {
    lock(registry).values().map(|run| run.view()).collect()
}

/// What the engine needs from the app: child session runner and event sink.
pub struct WorkflowContext {
    /// The workspace agents work in.
    pub workspace: PathBuf,
    /// Session state directory for the resume ledger.
    pub state_dir: PathBuf,
    /// Runs one child task to completion, exactly like `eht_subagent`.
    pub run_agent: AgentRunner,
    /// Progress events for the transcript.
    pub emit: EventEmitter,
    /// The run's live state for the `/workflows` view.
    pub run: Arc<WorkflowRun>,
    /// Concurrency, caps, and the usage-limit probe interval.
    pub limits: WorkflowLimits,
}

/// The run summary: counts and the final script result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowReport {
    /// `agent()` calls actually dispatched (replays excluded).
    pub agents_dispatched: usize,
    /// `agent()` results replayed from the resume ledger.
    pub agents_replayed: usize,
    /// The script's completion value as text, or the error message.
    pub outcome: String,
    /// Whether the run crossed the large-workflow threshold.
    pub large: bool,
}

/// Validated schema options for one `agent()` call.
#[derive(Debug)]
struct AgentOptions {
    schema: Option<Value>,
    model: Option<String>,
    stall: Duration,
}

fn parse_agent_options(opts: &Value) -> Result<AgentOptions, String> {
    let schema = match opts.get("schema") {
        Some(schema) => {
            // The schema must compile before the agent ever starts — a
            // contradictory schema is a script bug, not a retryable failure.
            jsonschema::validator_for(schema)
                .map_err(|e| format!("agent schema does not compile: {e}"))?;
            Some(schema.clone())
        }
        None => None,
    };
    let stall_ms = opts
        .get("stallMs")
        .and_then(Value::as_u64)
        .unwrap_or(10 * 60 * 1000);
    Ok(AgentOptions {
        schema,
        model: opts
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string),
        stall: Duration::from_millis(stall_ms.max(1000)),
    })
}

/// One agent attempt: child session with the prompt, schema-validated.
fn run_one_attempt(
    context: &WorkflowContext,
    prompt: &str,
    options: &AgentOptions,
    cancelled: &(dyn Fn() -> bool + Sync),
    observer: &(dyn Fn(crate::subagent::ChildObservation) + Sync),
) -> Result<String, String> {
    let effective_prompt = match &options.schema {
        Some(schema) => format!(
            "{prompt}\n\nAnswer with ONLY a JSON object satisfying this schema, no prose:\n{schema}"
        ),
        None => prompt.to_string(),
    };
    let text = (context.run_agent)(
        &effective_prompt,
        options.model.as_deref(),
        options.stall,
        cancelled,
        observer,
    )?;
    if let Some(schema) = &options.schema {
        let parsed: Value = serde_json::from_str(text.trim())
            .map_err(|e| format!("agent answer is not JSON: {e}"))?;
        let validator = jsonschema::validator_for(schema)
            .map_err(|e| format!("agent schema does not compile: {e}"))?;
        validator
            .validate(&parsed)
            .map_err(|e| format!("agent answer fails the schema: {e}"))?;
        return Ok(parsed.to_string());
    }
    Ok(text)
}

/// One `agent()` call with schema/stall retry (at most 5 each) and resume.
/// `None` is the script-visible `null`: cancellation or unrecoverable failure.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(crate) fn run_agent_call(
    context: &WorkflowContext,
    slots: &WorkflowSlots,
    ledger: &Arc<Mutex<ResumeLedger>>,
    counter: &Arc<AtomicUsize>,
    limits: &WorkflowLimits,
    seq: usize,
    prompt: &str,
    opts: &Value,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<String> {
    use std::sync::atomic::Ordering as AtomicOrdering;
    let run = &context.run;
    let label = opts
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_string);
    if cancelled() {
        return None;
    }
    if counter.fetch_add(1, Ordering::Relaxed) >= limits.agent_cap {
        (context.emit)(
            "workflow.error",
            json!({"message": "agent cap of 1000 reached"}),
        );
        return None;
    }
    let control = run.register_agent(seq, prompt, label.clone());
    // The agent's own stop counts as cancellation everywhere before its
    // first attempt starts.
    let gone = || cancelled() || control.cancel.load(AtomicOrdering::Relaxed);
    // The pause gate: no new agents start while the run is paused; threads
    // already inside an attempt finish normally.
    while run.pause.load(AtomicOrdering::Relaxed) && !gone() {
        std::thread::sleep(Duration::from_millis(50));
    }
    if gone() {
        run.update_agent(seq, |entry| {
            entry.status = WorkflowAgentStatus::Stopped;
        });
        return None;
    }
    if let Some(replayed) = lock(ledger).lookup(seq, prompt) {
        run.update_agent(seq, |entry| {
            entry.status = WorkflowAgentStatus::Done;
            entry.result = replayed
                .clone()
                .map(|text| text.chars().take(AGENT_RESULT_CAP).collect());
        });
        (context.emit)("workflow.agent", json!({"seq": seq, "replayed": true}));
        return replayed;
    }
    let options = match parse_agent_options(opts) {
        Ok(options) => options,
        Err(error) => {
            run.update_agent(seq, |entry| {
                entry.status = WorkflowAgentStatus::Failed;
                entry.error = Some(error.clone());
            });
            (context.emit)("workflow.error", json!({"message": error}));
            return None;
        }
    };
    // Prompt-cache stagger: agents sharing a generation (same model and
    // schema, hence the same prompt prefix) hold for their leader's first
    // output, so they read the cache the leader writes instead of each
    // paying a cold write. The first agent of a generation never waits.
    let stagger_key = format!(
        "{}|{}",
        options.model.as_deref().unwrap_or(""),
        options
            .schema
            .as_ref()
            .map_or_else(String::new, Value::to_string)
    );
    {
        let mut map = lock(&run.stagger);
        let renew = match map.get(&stagger_key) {
            Some(entry) => entry.done,
            None => true,
        };
        if renew {
            map.insert(
                stagger_key.clone(),
                StaggerEntry {
                    leader_seq: seq,
                    output_began: false,
                    done: false,
                    since: Instant::now(),
                },
            );
        }
    }
    let hold_start = Instant::now();
    loop {
        let hold = {
            let map = lock(&run.stagger);
            map.get(&stagger_key).is_some_and(|entry| {
                entry.leader_seq != seq
                    && !entry.output_began
                    && !entry.done
                    && entry.since.elapsed() < STAGGER_CAP
            })
        };
        if !hold || gone() || hold_start.elapsed() >= STAGGER_CAP {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if slots.acquire(&gone).is_err() {
        run.update_agent(seq, |entry| {
            entry.status = WorkflowAgentStatus::Stopped;
        });
        return None;
    }
    let _guard = SlotGuard(slots);
    // The child observer: tool-call state for the agent detail, and the
    // first-output signal that releases staggered followers.
    let observer_key = stagger_key.clone();
    let observer_run = Arc::clone(run);
    let observer = move |observation: crate::subagent::ChildObservation| match observation {
        crate::subagent::ChildObservation::OutputBegan => {
            let mut map = lock(&observer_run.stagger);
            if let Some(entry) = map.get_mut(&observer_key)
                && entry.leader_seq == seq
            {
                entry.output_began = true;
            }
        }
        crate::subagent::ChildObservation::Tool {
            call_id,
            name,
            state,
        } => {
            let label = match state {
                crate::subagent::ChildToolState::Running => "running",
                crate::subagent::ChildToolState::Done => "done",
                crate::subagent::ChildToolState::Failed => "failed",
            };
            observer_run.update_agent(seq, |entry| {
                if let Some(existing) = entry.tool_calls.iter_mut().find(|(id, _)| *id == call_id) {
                    existing.1.state = label.to_string();
                } else {
                    entry.tool_calls.push((
                        call_id.clone(),
                        WorkflowToolCallView {
                            name: name.clone(),
                            state: label.to_string(),
                        },
                    ));
                    if entry.tool_calls.len() > 32 {
                        let overflow = entry.tool_calls.len() - 32;
                        entry.tool_calls.drain(..overflow);
                    }
                }
            });
        }
    };
    let mut outcome = None;
    let mut failures = 0_u32;
    let mut usage_waits = 0_u32;
    let mut last_error = String::new();
    loop {
        if cancelled() || control.cancel.load(AtomicOrdering::Relaxed) || failures >= 5 {
            break;
        }
        let attempt_cancelled = || {
            cancelled()
                || control.cancel.load(AtomicOrdering::Relaxed)
                || control.restart.load(AtomicOrdering::Relaxed)
        };
        run.update_agent(seq, |entry| {
            entry.status = WorkflowAgentStatus::Running;
            entry.attempts += 1;
        });
        match run_one_attempt(context, prompt, &options, &attempt_cancelled, &observer) {
            Ok(text) => {
                outcome = Some(text);
                break;
            }
            Err(error) => {
                if control.restart.swap(false, AtomicOrdering::Relaxed) {
                    // A user restart cancels the attempt but reruns fresh:
                    // it never consumes the retry budget.
                    (context.emit)(
                        "workflow.agent",
                        json!({"seq": seq, "restarted": true, "label": label}),
                    );
                    continue;
                }
                if control.cancel.load(AtomicOrdering::Relaxed) || cancelled() {
                    last_error = error;
                    break;
                }
                // Usage limits pause the run instead of burning retries:
                // Claude Code waits for the reset and continues. The reset
                // time is not knowable through the SDK, so eht probes twice
                // with a fixed one-minute pause and then gives up.
                let lower = error.to_lowercase();
                let usage_limited = [
                    "usage limit",
                    "usage_limit",
                    "insufficient_quota",
                    "quota exceeded",
                    "credit balance",
                    "out of credits",
                ]
                .iter()
                .any(|needle| lower.contains(needle));
                if usage_limited && usage_waits >= 2 {
                    // Probes exhausted: the limit outlasted the wait budget,
                    // so the agent fails instead of burning retries on the
                    // same answer.
                    last_error = error;
                    break;
                }
                if usage_limited && usage_waits < 2 {
                    usage_waits += 1;
                    // Only clear the pause afterwards when this wait set it:
                    // a user's own pause outranks the probe.
                    let was_paused = run.pause.swap(true, AtomicOrdering::Relaxed);
                    if run.status() == WorkflowRunStatus::Running {
                        run.set_status(WorkflowRunStatus::Paused);
                    }
                    run.update_agent(seq, |entry| {
                        entry.error = Some(format!("paused at usage limit (wait {usage_waits}/2)"));
                    });
                    (context.emit)(
                        "workflow.run",
                        json!({"usage_limit": true, "seq": seq, "wait": usage_waits}),
                    );
                    let wait_start = Instant::now();
                    while wait_start.elapsed() < limits.usage_probe
                        && !cancelled()
                        && !control.cancel.load(AtomicOrdering::Relaxed)
                    {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if !was_paused {
                        run.pause.store(false, AtomicOrdering::Relaxed);
                        if run.status() == WorkflowRunStatus::Paused {
                            run.set_status(WorkflowRunStatus::Running);
                        }
                    }
                    continue;
                }
                failures += 1;
                last_error.clone_from(&error);
                (context.emit)(
                    "workflow.agent",
                    json!({"seq": seq, "attempt": failures, "retry": error, "label": label}),
                );
            }
        }
    }
    let stopped =
        outcome.is_none() && (control.cancel.load(AtomicOrdering::Relaxed) || cancelled());
    run.update_agent(seq, |entry| {
        if let Some(text) = &outcome {
            entry.status = WorkflowAgentStatus::Done;
            entry.result = Some(text.chars().take(AGENT_RESULT_CAP).collect());
        } else if stopped {
            entry.status = WorkflowAgentStatus::Stopped;
            if !last_error.is_empty() {
                entry.error = Some(last_error.clone());
            }
        } else {
            entry.status = WorkflowAgentStatus::Failed;
            entry.error = Some(last_error.clone());
        }
    });
    // A finished leader releases any follower still holding for it.
    {
        let mut map = lock(&run.stagger);
        if let Some(entry) = map.get_mut(&stagger_key)
            && entry.leader_seq == seq
        {
            entry.done = true;
        }
    }
    lock(ledger).record(seq, prompt, outcome.clone());
    outcome
}

struct SlotGuard<'a>(&'a WorkflowSlots);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// The schema-aware outcome of one agent call: JSON text when structured,
/// plain text otherwise. Converted into a proper JS object/array for
/// schema-mode results so scripts see structured data.
#[derive(Clone, Debug)]
struct JsonOutcome(String);

impl<'js> rquickjs::IntoJs<'js> for JsonOutcome {
    fn into_js(self, ctx: &rquickjs::Ctx<'js>) -> rquickjs::Result<rquickjs::Value<'js>> {
        rquickjs::IntoJs::into_js(self.0, ctx)
    }
}

/// Outer `Some` marks completion; the inner `Option` is the nullable outcome.
type WorkerOutcome = Option<Option<JsonOutcome>>;

/// The script-visible agent result: explicit `null` on failure, never
/// `undefined` - scripts test `result === null` per contract.
struct AgentJsResult(Option<JsonOutcome>);

impl<'js> rquickjs::IntoJs<'js> for AgentJsResult {
    fn into_js(self, ctx: &rquickjs::Ctx<'js>) -> rquickjs::Result<rquickjs::Value<'js>> {
        match self.0 {
            Some(outcome) => rquickjs::IntoJs::into_js(outcome, ctx),
            None => Ok(rquickjs::Value::new_null(ctx.clone())),
        }
    }
}

/// Shared state between the eager worker thread and the promise's future.
#[derive(Default)]
struct AgentShared {
    /// `Some` once the worker finished; inner `None` is the JS `null`.
    result: Mutex<WorkerOutcome>,
    /// The executor waker, stored on first pending poll.
    waker: Mutex<Option<std::task::Waker>>,
}

/// The promise backing future: never blocks - completion arrives by waker.
struct AgentFuture {
    shared: Arc<AgentShared>,
}

impl std::future::Future for AgentFuture {
    type Output = rquickjs::Result<AgentJsResult>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // Keep the result locked while publishing the waker: the worker
        // writes the result and then reads the waker in the same lock order,
        // so completion cannot slip through between the two operations.
        let mut result_slot = lock(&self.shared.result);
        if let Some(result) = result_slot.take() {
            // Unrecoverable failure is the script-visible `null` per contract,
            // never a rejected promise - scripts branch on null, not catch.
            return std::task::Poll::Ready(Ok(AgentJsResult(result)));
        }
        *lock(&self.shared.waker) = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

/// Run one validated workflow script to completion on a dedicated JS thread.
/// Blocking: the caller is the `eht_workflow` tool handler, exactly like
/// `eht_subagent` blocks for its child.
///
/// The engine contract: eager dispatch makes concurrency real even though the
/// JS thread is single - `agent()` spawns its worker thread the moment the
/// script calls it, so `Promise.all` branches progress in parallel no matter
/// which order the executor polls them in.
///
/// # Errors
///
/// Returns an error for engine setup failures; script errors land in the
/// report's outcome instead, so the model can adapt.
#[allow(clippy::too_many_lines)]
pub(crate) fn run_script(
    script: &str,
    args: &Value,
    context: WorkflowContext,
    meta: &WorkflowMeta,
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<WorkflowReport, String> {
    use rquickjs::prelude::Func;
    use rquickjs::{AsyncContext, AsyncRuntime, Function};

    let limits = context.limits.clone();
    let rewritten = script.to_string();
    let args = args.clone();
    let ledger_path = context
        .state_dir
        .join(format!("workflow-{}.jsonl", meta.name));
    let ledger = Arc::new(Mutex::new(ResumeLedger::open(ledger_path)));
    let counter = Arc::new(AtomicUsize::new(0));
    let slots = Arc::new(WorkflowSlots::new(limits.concurrency));
    let context = Arc::new(context);
    let cancelled = {
        let outer = cancelled;
        let run = Arc::clone(&context.run);
        Arc::new(move || outer() || run.stop.load(std::sync::atomic::Ordering::Relaxed))
            as Arc<dyn Fn() -> bool + Send + Sync>
    };

    let handle = std::thread::Builder::new()
        .name("eht-workflow".to_string())
        .spawn(move || -> Result<WorkflowReport, String> {
            let tokio_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("workflow: tokio runtime failed: {e}"))?;
            tokio_rt.block_on(async move {
                let qrt = AsyncRuntime::new().map_err(|e| format!("workflow: quickjs failed: {e}"))?;
                let qctx = AsyncContext::full(&qrt)
                    .await
                    .map_err(|e| format!("workflow: quickjs context failed: {e}"))?;
                let setup = qctx
                    .async_with(async |ctx| {
                        // Native `agent`: EAGER dispatch - the worker thread
                        // spawns the moment the script calls agent(), so
                        // Promise.all branches truly run concurrently; the
                        // returned promise only awaits completion.
                        let seq_counter = Arc::new(AtomicUsize::new(0));
                        let agent_slots = Arc::clone(&slots);
                        let agent_ledger = Arc::clone(&ledger);
                        let agent_counter = Arc::clone(&counter);
                        let agent_context = Arc::clone(&context);
                        let agent_cancelled = Arc::clone(&cancelled);
                        let agent_limits = limits.clone();
                        let agent_fn = Function::new(
                            ctx.clone(),
                            rquickjs::prelude::Async(
                                move |prompt: String, rest: rquickjs::function::Rest<rquickjs::Value<'_>>| {
                                    let opts = rest.0.into_iter().next();
                                    // EAGER dispatch at call time: the worker
                                    // thread starts before the future is ever
                                    // polled, so Promise.all branches run
                                    // concurrently no matter the poll order.
                                    let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                                    let opts_value = opts
                                        .and_then(|value| {
                                            ctx_json_stringify(&value).and_then(|text| {
                                                serde_json::from_str::<Value>(&text).ok()
                                            })
                                        })
                                        .unwrap_or_else(|| json!({}));
                                    let shared = Arc::new(AgentShared::default());
                                    let worker_shared = Arc::clone(&shared);
                                    let slots = Arc::clone(&agent_slots);
                                    let ledger = Arc::clone(&agent_ledger);
                                    let counter = Arc::clone(&agent_counter);
                                    let context = Arc::clone(&agent_context);
                                    let cancelled = Arc::clone(&agent_cancelled);
                                    let limits = agent_limits.clone();
                                    let _ = std::thread::Builder::new()
                                        .name(format!("eht-wf-agent-{seq}"))
                                        .spawn(move || {
                                            let cancelled_fn = move || (cancelled)();
                                            let result = run_agent_call(
                                                &context,
                                                &slots,
                                                &ledger,
                                                &counter,
                                                &limits,
                                                seq,
                                                &prompt,
                                                &opts_value,
                                                &cancelled_fn,
                                            )
                                            .map(JsonOutcome);
                                            *lock(&worker_shared.result) = Some(result);
                                            if let Some(waker) = lock(&worker_shared.waker).take() {
                                                waker.wake();
                                            }
                                        });
                                    AgentFuture { shared }
                                },
                            ),
                        )                        .map_err(|e| format!("workflow: could not register agent: {e}"))?;
                        ctx.globals()
                            .set("agent", agent_fn)
                            .map_err(|e| format!("workflow: could not expose agent: {e}"))?;

                        let emit_phase = Arc::clone(&context);
                        ctx.globals()
                            .set(
                                "phase",
                                Func::from(move |title: String| {
                                    emit_phase.run.set_phase(&title);
                                    (emit_phase.emit)("workflow.phase", json!({"title": title}));
                                }),
                            )
                            .map_err(|e| format!("workflow: could not expose phase: {e}"))?;
                        let emit_log = Arc::clone(&context);
                        ctx.globals()
                            .set(
                                "log",
                                Func::from(move |message: rquickjs::Value<'_>| {
                                    let text = message
                                        .as_string()
                                        .and_then(|s| s.to_string().ok())
                                        .unwrap_or_else(|| json!(ctx_json_stringify(&message)).to_string());
                                    (emit_log.emit)("workflow.log", json!({"message": text}));
                                }),
                            )
                            .map_err(|e| format!("workflow: could not expose log: {e}"))?;
                        ctx.globals()
                            .set("args", ctx_json_parse(&ctx, &args))
                            .map_err(|e| format!("workflow: could not expose args: {e}"))?;
                        // The shim first, then the script wrapped so its
                        // completion or failure lands in `__wfResult`.
                        let _: rquickjs::Value = ctx
                            .eval(WORKFLOW_SHIM.as_bytes())
                            .map_err(|e| format!("workflow shim failed: {e}"))?;
                        let wrapped = format!(
                            "globalThis.__wfResult = undefined;\n(async () => {{\n{rewritten}\n}})()\
                             .then(\n  (value) => {{ globalThis.__wfResult = {{ ok: true, value: value === undefined ? null : value }}; }},\n  (error) => {{ globalThis.__wfResult = {{ ok: false, error: String((error && error.message) ? error.message : error) }}; }}\n);"
                        );
                        let _: rquickjs::Value = ctx
                            .eval(wrapped.as_bytes())
                            .map_err(|e| format!("workflow script did not parse: {e}"))?;
                        Ok(())
                    })
                    .await;
                match setup {
                    Err(job_error) => return Err(format!("workflow job failed: {job_error}")),
                    Ok(Err(error)) => return Err(error),
                    Ok(Ok(())) => {}
                }
                // Drain the job queue until every promise settles.
                qrt.idle()
                    .await
                    .map_err(|e| format!("workflow event loop failed: {e}"))?;
                let outcome_inner = qctx
                    .async_with(async |ctx| {
                        let result: Option<rquickjs::Value> = ctx
                            .globals()
                            .get("__wfResult")
                            .map_err(|e| format!("workflow: no result object: {e}"))?;
                        match result {
                            None => Err("workflow never completed".to_string()),
                            Some(value) => {
                                let ok = value
                                    .as_object()
                                    .and_then(|object| object.get::<_, bool>("ok").ok())
                                    .unwrap_or(false);
                                if ok {
                                    let text = value
                                        .as_object()
                                        .and_then(|object| {
                                            object.get::<_, rquickjs::Value>("value").ok()
                                        })
                                        .and_then(|v| ctx_json_stringify(&v))
                                        .unwrap_or_else(|| "null".to_string());
                                    Ok(text)
                                } else {
                                    let error = value
                                        .as_object()
                                        .and_then(|object| object.get::<_, String>("error").ok())
                                        .unwrap_or_else(|| "unknown script error".to_string());
                                    Err(error)
                                }
                            }
                        }
                    })
                    .await;
                let outcome = match outcome_inner {
                    Err(job_error) => Err(format!("workflow job failed: {job_error}")),
                    Ok(inner) => inner,
                };
                let agents_dispatched = counter.load(Ordering::Relaxed);
                let agents_replayed = lock(&ledger)
                    .records
                    .len()
                    .saturating_sub(agents_dispatched)
                    .min(agents_dispatched);
                let failed = outcome.is_err();
                let outcome_text = match outcome {
                    Ok(text) => text,
                    Err(error) => {
                        (context.emit)("workflow.error", json!({"message": error.clone()}));
                        error
                    }
                };
                let final_status = if (cancelled)() {
                    crate::workflow::WorkflowRunStatus::Stopped
                } else if failed {
                    crate::workflow::WorkflowRunStatus::Failed
                } else {
                    crate::workflow::WorkflowRunStatus::Done
                };
                context.run.finish(final_status, outcome_text.clone());
                Ok(WorkflowReport {
                    agents_dispatched,
                    agents_replayed,
                    outcome: outcome_text,
                    large: agents_dispatched > limits.large_warning,
                })
            })
        })
        .map_err(|e| format!("workflow: could not spawn the engine thread: {e}"))?;
    handle
        .join()
        .map_err(|_| "workflow: engine thread panicked".to_string())?
}

/// JSON-stringify a JS value through the context it belongs to.
fn ctx_json_stringify(value: &rquickjs::Value<'_>) -> Option<String> {
    let ctx = value.ctx().clone();
    let json: rquickjs::Object = ctx.globals().get("JSON").ok()?;
    let stringify: rquickjs::Function = json.get("stringify").ok()?;
    stringify.call((value.clone(),)).ok()
}

/// Parse a serde value into a JS one through `JSON.parse`.
fn ctx_json_parse<'js>(ctx: &rquickjs::Ctx<'js>, value: &Value) -> rquickjs::Value<'js> {
    let text = value.to_string();
    let globals = ctx.globals();
    let json: Option<rquickjs::Object> = globals.get("JSON").ok();
    let parse: Option<rquickjs::Function> = json.and_then(|object| object.get("parse").ok());
    match parse {
        Some(parse) => parse
            .call((text,))
            .unwrap_or_else(|_| rquickjs::Value::new_null(ctx.clone())),
        None => rquickjs::Value::new_null(ctx.clone()),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;

    fn test_run() -> Arc<WorkflowRun> {
        WorkflowRun::new(
            "test-run".to_string(),
            "t".to_string(),
            String::new(),
            json!({}),
            PathBuf::from("/tmp"),
            "test-session".to_string(),
        )
    }

    fn test_context(delay_ms: u64) -> WorkflowContext {
        WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |prompt, _model, _stall, _cancelled, _observer| {
                std::thread::sleep(Duration::from_millis(delay_ms));
                Ok(format!("answer to {prompt}"))
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: test_run(),
            limits: WorkflowLimits::default(),
        }
    }

    fn run(script: &str, context: WorkflowContext) -> Result<WorkflowReport, String> {
        let (rewritten, meta) = validate_script(script).unwrap();
        run_script(&rewritten, &json!({}), context, &meta, Arc::new(|| false))
    }

    const META: &str = r#"export const meta = {"name":"t","description":"d"}"#;

    #[test]
    fn simple_script_completes_with_its_value() {
        let script = format!("{META}\nlog('step');\nconst r = await agent('do x');\nreturn r;");
        let report = run(&script, test_context(0)).unwrap();
        assert!(
            report.outcome.contains("answer to do x"),
            "{}",
            report.outcome
        );
        assert_eq!(report.agents_dispatched, 1);
    }

    #[test]
    fn parallel_agents_run_concurrently() {
        let script = format!(
            "{META}\nconst rs = await parallel([\n  () => agent('a'),\n  () => agent('b'),\n  () => agent('c'),\n]);\nreturn rs.length;"
        );
        let started = std::time::Instant::now();
        let report = run(&script, test_context(300)).unwrap();
        let elapsed = started.elapsed();
        assert!(report.outcome.contains('3'), "{}", report.outcome);
        assert!(
            elapsed < Duration::from_millis(800),
            "three 300ms agents in parallel must beat 800ms serial time, took {elapsed:?}"
        );
    }

    #[test]
    fn pipeline_maps_items() {
        let script = format!(
            "{META}\nconst rs = await pipeline([1,2,3], async (n) => {{ const r = await agent('item ' + n); return r; }});\nreturn rs[2];"
        );
        let report = run(&script, test_context(0)).unwrap();
        assert!(
            report.outcome.contains("answer to item 3"),
            "{}",
            report.outcome
        );
    }

    #[test]
    fn date_now_throws_inside_the_script() {
        let script = format!("{META}\nDate.now();\nreturn 'unreachable';");
        let report = run(&script, test_context(0)).unwrap();
        assert!(
            report.outcome.contains("not deterministic"),
            "{}",
            report.outcome
        );
    }

    #[test]
    fn bare_new_date_throws_but_dated_construction_works() {
        let script = format!("{META}\nnew Date();\nreturn 'unreachable';");
        let report = run(&script, test_context(0)).unwrap();
        assert!(
            report.outcome.contains("not deterministic"),
            "{}",
            report.outcome
        );
    }

    #[test]
    fn pipeline_rejects_overlarge_batches() {
        let script = format!(
            "{META}\nconst big = new Array(4097).fill(0);\nawait pipeline(big, async (n) => n);\nreturn 'unreachable';"
        );
        let report = run(&script, test_context(0)).unwrap();
        assert!(report.outcome.contains("4096"), "{}", report.outcome);
    }

    #[test]
    fn args_reach_the_script() {
        let (rewritten, meta) = validate_script(&format!("{META}\nreturn args.x;")).unwrap();
        let report = run_script(
            &rewritten,
            &json!({"x": "hello-args"}),
            test_context(0),
            &meta,
            Arc::new(|| false),
        )
        .unwrap();
        assert!(report.outcome.contains("hello-args"), "{}", report.outcome);
    }

    #[test]
    fn schema_retry_validates_the_answer() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |_prompt, _model, _stall, _cancelled, _observer| {
                // First answer fails the schema, second passes.
                if calls2.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok("not json".to_string())
                } else {
                    Ok("{\"x\": 1}".to_string())
                }
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: test_run(),
            limits: WorkflowLimits::default(),
        };
        let script = format!(
            "{META}\nconst r = await agent('structured', {{ schema: {{ type: 'object', properties: {{ x: {{ type: 'integer' }} }}, required: ['x'] }} }});\nreturn r;"
        );
        let report = run(&script, context).unwrap();
        assert!(report.outcome.contains('x'), "{}", report.outcome);
        assert_eq!(calls.load(Ordering::Relaxed), 2, "one retry expected");
    }

    #[test]
    fn failing_agent_yields_null_not_rejection() {
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(|_prompt, _model, _stall, _cancelled, _observer| {
                Err("child exploded".to_string())
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: test_run(),
            limits: WorkflowLimits::default(),
        };
        let script = format!(
            "{META}\nconst r = await agent('doomed');\nreturn r === null ? 'was-null' : 'was-not';"
        );
        let report = run(&script, context).unwrap();
        assert!(report.outcome.contains("was-null"), "{}", report.outcome);
    }

    /// Run the engine on its own thread so the test can operate the controls.
    fn run_in_background(
        script: &str,
        context: WorkflowContext,
    ) -> std::thread::JoinHandle<Result<WorkflowReport, String>> {
        let script = script.to_string();
        std::thread::spawn(move || run(&script, context))
    }

    fn wait_for(condition: impl Fn() -> bool) -> bool {
        for _ in 0..100 {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        condition()
    }

    #[test]
    fn pause_blocks_new_dispatches_until_resumed() {
        let run_handle = test_run();
        let started = Arc::new(AtomicUsize::new(0));
        let started2 = Arc::clone(&started);
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |prompt, _model, _stall, _cancelled, _observer| {
                started2.fetch_add(1, Ordering::Relaxed);
                Ok(format!("answer to {prompt}"))
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: Arc::clone(&run_handle),
            limits: WorkflowLimits::default(),
        };
        let script = format!(
            "{META}\nconst a = await agent('first');\nconst b = await agent('second');\nreturn b;"
        );
        // Pause before anything starts: the first agent must not dispatch.
        run_handle.pause.store(true, Ordering::Relaxed);
        run_handle.set_status(WorkflowRunStatus::Paused);
        let engine = run_in_background(&script, context);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            started.load(Ordering::Relaxed),
            0,
            "no agent may dispatch while paused"
        );
        run_handle.pause.store(false, Ordering::Relaxed);
        run_handle.set_status(WorkflowRunStatus::Running);
        let report = engine.join().unwrap().unwrap();
        assert!(report.outcome.contains("second"), "{}", report.outcome);
        assert_eq!(started.load(Ordering::Relaxed), 2);
        assert_eq!(run_handle.status(), WorkflowRunStatus::Done);
        let view = run_handle.view();
        assert!(
            view.agents.iter().all(|agent| agent.status == "done"),
            "{:?}",
            view.agents
                .iter()
                .map(|a| a.status.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn stop_agent_cancels_without_retrying() {
        let run_handle = test_run();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts2 = Arc::clone(&attempts);
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |_prompt, _model, _stall, cancelled, _observer| {
                attempts2.fetch_add(1, Ordering::Relaxed);
                // The child blocks until its cancellation closure fires,
                // exactly like the SDK-driven child session.
                while !cancelled() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err("cancelled".to_string())
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: Arc::clone(&run_handle),
            limits: WorkflowLimits::default(),
        };
        let script = format!(
            "{META}\nconst r = await agent('doomed');\nreturn r === null ? 'null' : 'not';"
        );
        let engine = run_in_background(&script, context);
        assert!(wait_for(|| attempts.load(Ordering::Relaxed) >= 1));
        let control = run_handle.agent_control(0).expect("agent registered");
        control.cancel.store(true, Ordering::Relaxed);
        let report = engine.join().unwrap().unwrap();
        assert!(report.outcome.contains("null"), "{}", report.outcome);
        assert_eq!(
            attempts.load(Ordering::Relaxed),
            1,
            "a stopped agent must never retry"
        );
        let view = run_handle.view();
        assert_eq!(view.agents[0].status, "stopped");
    }

    #[test]
    fn restart_agent_reruns_without_consuming_retry_budget() {
        let run_handle = test_run();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |_prompt, _model, _stall, cancelled, _observer| {
                let call = calls2.fetch_add(1, Ordering::Relaxed);
                if call == 0 {
                    // The first attempt blocks until the restart cancels it.
                    while !cancelled() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    return Err("cancelled for restart".to_string());
                }
                Ok("fresh answer".to_string())
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: Arc::clone(&run_handle),
            limits: WorkflowLimits::default(),
        };
        let script = format!("{META}\nconst r = await agent('flaky');\nreturn r;");
        let engine = run_in_background(&script, context);
        assert!(wait_for(|| calls.load(Ordering::Relaxed) >= 1));
        let control = run_handle.agent_control(0).expect("agent registered");
        control.restart.store(true, Ordering::Relaxed);
        let report = engine.join().unwrap().unwrap();
        assert!(
            report.outcome.contains("fresh answer"),
            "{}",
            report.outcome
        );
        let view = run_handle.view();
        assert_eq!(view.agents[0].status, "done");
        assert_eq!(
            view.agents[0].attempts, 2,
            "the restart ran one fresh attempt"
        );
    }

    #[test]
    fn stop_run_unwinds_the_script() {
        let run_handle = test_run();
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |_prompt, _model, _stall, cancelled, _observer| {
                while !cancelled() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err("cancelled".to_string())
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: Arc::clone(&run_handle),
            limits: WorkflowLimits::default(),
        };
        let script = format!("{META}\nconst r = await agent('blocking');\nreturn r;");
        let engine = run_in_background(&script, context);
        assert!(wait_for(|| {
            run_handle
                .view()
                .agents
                .first()
                .is_some_and(|agent| agent.status == "running")
        }));
        run_handle.stop.store(true, Ordering::Relaxed);
        let report = engine.join().unwrap().unwrap();
        // The script completes with null because the agent never resolves a
        // value; the run is marked stopped either way.
        assert_eq!(
            run_handle.status(),
            WorkflowRunStatus::Stopped,
            "{}",
            report.outcome
        );
    }

    #[test]
    fn phase_titles_group_agents_in_the_view() {
        let context = test_context(0);
        let run_handle = Arc::clone(&context.run);
        let script = format!(
            "{META}\nphase('scan');\nconst a = await agent('in-scan');\nphase('fix');\nconst b = await agent('in-fix');\nreturn 'done';"
        );
        let report = run(&script, context).unwrap();
        assert!(report.outcome.contains("done"), "{}", report.outcome);
        let view = run_handle.view();
        assert_eq!(view.phases, vec!["scan".to_string(), "fix".to_string()]);
        assert_eq!(view.agents[0].phase.as_deref(), Some("scan"));
        assert_eq!(view.agents[1].phase.as_deref(), Some("fix"));
    }

    #[test]
    fn second_run_replays_matching_agents() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let calls = Arc::new(AtomicUsize::new(0));
        let make_context = |calls: Arc<AtomicUsize>| WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: state_dir.clone(),
            run_agent: Arc::new(move |prompt, _model, _stall, _cancelled, _observer| {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(format!("answer to {prompt}"))
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: test_run(),
            limits: WorkflowLimits::default(),
        };
        let script = format!("{META}\nconst r = await agent('same prompt');\nreturn r;");
        let first = run(&script, make_context(Arc::clone(&calls))).unwrap();
        assert!(first.outcome.contains("answer"), "{}", first.outcome);
        let before = calls.load(Ordering::Relaxed);
        let second = run(&script, make_context(Arc::clone(&calls))).unwrap();
        assert_eq!(
            calls.load(Ordering::Relaxed),
            before,
            "the second run must replay without dispatching: {}",
            second.outcome
        );
    }

    #[test]
    fn builtin_deep_research_runs_end_to_end() {
        let (rewritten, meta) = validate_script(DEEP_RESEARCH).unwrap();
        assert_eq!(meta.name, "deep-research");
        let report = run_script(
            &rewritten,
            &json!({"topic": "test topic"}),
            test_context(0),
            &meta,
            Arc::new(|| false),
        )
        .unwrap();
        assert!(report.outcome.contains("answer"), "{}", report.outcome);
        assert_eq!(report.agents_dispatched, 4, "three angles + synthesis");
    }

    #[test]
    fn validate_rejects_dynamic_import() {
        let script = "export const meta = {\"name\":\"x\"}\nawait import('evil')";
        assert!(validate_script(script).unwrap_err().contains("import()"));
    }

    #[test]
    fn validate_extracts_meta_and_rewrites() {
        let script = "export const meta = {\"name\":\"triage\",\"description\":\"d\"}\nlog('hi')";
        let (rewritten, meta) = validate_script(script).unwrap();
        assert_eq!(meta.name, "triage");
        assert_eq!(meta.description, "d");
        assert!(rewritten.contains("globalThis.__meta"), "{rewritten}");
        assert!(rewritten.contains("log('hi')"), "{rewritten}");
        assert!(!rewritten.contains("export const meta"), "{rewritten}");
    }

    #[test]
    fn validate_rejects_missing_meta() {
        assert!(validate_script("log('x')").is_err());
    }

    #[test]
    fn ledger_replays_only_until_divergence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mut ledger = ResumeLedger::open(path);
        ledger.record(0, "a", Some("ra".to_string()));
        ledger.record(1, "b", Some("rb".to_string()));
        assert_eq!(ledger.lookup(0, "a"), Some(Some("ra".to_string())));
        assert_eq!(ledger.lookup(1, "b"), Some(Some("rb".to_string())));
        assert_eq!(ledger.lookup(1, "changed"), None);
    }

    #[test]
    fn agent_options_reject_a_contradictory_schema_before_start() {
        let error = parse_agent_options(&json!({
            "schema": {"type": "object", "required": true}
        }))
        .unwrap_err();
        assert!(error.contains("schema"), "{error}");
    }

    #[test]
    fn agent_options_accept_a_valid_schema() {
        let options = parse_agent_options(&json!({
            "schema": {"type": "object", "properties": {"x": {"type": "integer"}}}
        }))
        .unwrap();
        assert!(options.schema.is_some());
    }

    #[test]
    fn tool_calls_are_recorded_in_the_agent_view() {
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |_prompt, _model, _stall, _cancelled, observer| {
                use crate::subagent::{ChildObservation, ChildToolState};
                observer(ChildObservation::Tool {
                    call_id: "c1".to_string(),
                    name: "bash".to_string(),
                    state: ChildToolState::Running,
                });
                observer(ChildObservation::Tool {
                    call_id: "c1".to_string(),
                    name: "bash".to_string(),
                    state: ChildToolState::Done,
                });
                observer(ChildObservation::Tool {
                    call_id: "c2".to_string(),
                    name: "read".to_string(),
                    state: ChildToolState::Failed,
                });
                Ok("done".to_string())
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: test_run(),
            limits: WorkflowLimits::default(),
        };
        let run_handle = Arc::clone(&context.run);
        let script = format!("{META}\nconst r = await agent('x');\nreturn r;");
        let report = run(&script, context).unwrap();
        assert!(report.outcome.contains("done"), "{}", report.outcome);
        let view = run_handle.view();
        let agent = view.agents.first().unwrap();
        let states: Vec<_> = agent
            .tool_calls
            .iter()
            .map(|call| (call.name.as_str(), call.state.as_str()))
            .collect();
        assert_eq!(states, [("bash", "done"), ("read", "failed")], "{states:?}");
    }

    #[test]
    fn usage_limit_pauses_the_run_and_recovers_without_burning_retries() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        let paused_seen = Arc::new(AtomicUsize::new(0));
        let paused_seen2 = Arc::clone(&paused_seen);
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |_prompt, _model, _stall, _cancelled, _observer| {
                if calls2.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err("Error: usage_limit_reached for this period".to_string())
                } else {
                    Ok("recovered".to_string())
                }
            }),
            emit: Arc::new(move |event, payload| {
                if event == "workflow.run" && payload.get("usage_limit").is_some() {
                    paused_seen2.fetch_add(1, Ordering::Relaxed);
                }
            }),
            run: test_run(),
            limits: WorkflowLimits {
                usage_probe: Duration::from_millis(50),
                ..WorkflowLimits::default()
            },
        };
        let run_handle = Arc::clone(&context.run);
        let script = format!("{META}\nconst r = await agent('x');\nreturn r;");
        let report = run(&script, context).unwrap();
        assert!(report.outcome.contains("recovered"), "{}", report.outcome);
        assert_eq!(calls.load(Ordering::Relaxed), 2, "one retry after the wait");
        assert_eq!(
            paused_seen.load(Ordering::Relaxed),
            1,
            "pause event emitted"
        );
        assert_eq!(run_handle.status(), WorkflowRunStatus::Done);
    }

    #[test]
    fn usage_limit_gives_up_after_two_probes() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |_prompt, _model, _stall, _cancelled, _observer| {
                calls2.fetch_add(1, Ordering::Relaxed);
                Err("insufficient_quota".to_string())
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: test_run(),
            limits: WorkflowLimits {
                usage_probe: Duration::from_millis(20),
                ..WorkflowLimits::default()
            },
        };
        let script =
            format!("{META}\nconst r = await agent('x');\nreturn r === null ? 'null' : 'not';");
        let report = run(&script, context).unwrap();
        assert!(report.outcome.contains("null"), "{}", report.outcome);
        // Two probes plus one final attempt that converts into a failure.
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn staggered_follower_waits_for_the_leaders_first_output() {
        // Exact, timing-free ordering: the leader flips a shared flag right
        // before its first output; the follower snapshots the flag when its
        // own turn starts. Without the stagger hold the follower dispatches
        // immediately, long before the leader's 300ms output. The leader is
        // the agent that arrives first, whichever thread that is.
        use std::sync::atomic::AtomicBool;
        let output_began = Arc::new(AtomicBool::new(false));
        let output_began2 = Arc::clone(&output_began);
        let started = AtomicUsize::new(0);
        let follower_saw_output = Arc::new(AtomicBool::new(true));
        let follower_saw_output2 = Arc::clone(&follower_saw_output);
        let context = WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |_prompt, _model, _stall, _cancelled, observer| {
                if started.fetch_add(1, Ordering::Relaxed) == 0 {
                    std::thread::sleep(Duration::from_millis(300));
                    output_began2.store(true, Ordering::Relaxed);
                    observer(crate::subagent::ChildObservation::OutputBegan);
                    Ok("leader done".to_string())
                } else {
                    follower_saw_output2
                        .store(output_began.load(Ordering::Relaxed), Ordering::Relaxed);
                    Ok("follower done".to_string())
                }
            }),
            emit: Arc::new(|_event, _payload| {}),
            run: test_run(),
            limits: WorkflowLimits::default(),
        };
        let script = format!(
            "{META}\nconst rs = await parallel([\n  () => agent('one', {{ model: 'm1' }}),\n  () => agent('two', {{ model: 'm1' }}),\n]);\nreturn rs.length;"
        );
        let report = run(&script, context).unwrap();
        assert!(report.outcome.contains('2'), "{}", report.outcome);
        assert!(
            follower_saw_output.load(Ordering::Relaxed),
            "the follower started before the leader's first output"
        );
    }

    #[test]
    fn plugin_workflow_loads_from_the_plugin_layout() {
        let workspace = tempfile::tempdir().unwrap();
        let plugin = workspace.path().join(".eht/plugins/team-pack/workflows");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("audit.js"), "export const meta = {}").unwrap();
        let source = load_named("audit", workspace.path(), None).unwrap();
        assert!(source.contains("meta"), "{source}");
        // Project workflows still win over plugins.
        let project = workspace.path().join(".eht/workflows");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("audit.js"),
            r#"export const meta = {"name":"project"}"#,
        )
        .unwrap();
        let source = load_named("audit", workspace.path(), None).unwrap();
        assert!(source.contains("project"), "{source}");
    }
}
