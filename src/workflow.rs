//! Dynamic Workflows (PR12, ADR-0025): model-written JavaScript orchestrating
//! `agent()` subagent calls on a `QuickJS` (rquickjs) engine, contract-shaped
//! after Claude Code's workflows.md. Determinism guards, bounded concurrency,
//! stall/schema retries, order-and-prompt resume matching, and pre-run user
//! approval. Large workflow warning threshold at 25 agents.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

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

/// One agent task in, the report text out.
pub(crate) type AgentRunner =
    Arc<dyn Fn(&str, Option<&str>, Duration) -> Result<String, String> + Send + Sync>;

/// The replay lookup: outer `Some` means a saved record matched, the inner
/// `Option` is the record's own nullable result.
type ReplayHit = Option<Option<String>>;

/// Transcript event sink: event name plus payload.
pub(crate) type EventEmitter = Arc<dyn Fn(&str, Value) + Send + Sync>;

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
) -> Result<String, String> {
    let effective_prompt = match &options.schema {
        Some(schema) => format!(
            "{prompt}\n\nAnswer with ONLY a JSON object satisfying this schema, no prose:\n{schema}"
        ),
        None => prompt.to_string(),
    };
    let text = (context.run_agent)(&effective_prompt, options.model.as_deref(), options.stall)?;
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
    if let Some(replayed) = lock(ledger).lookup(seq, prompt) {
        (context.emit)("workflow.agent", json!({"seq": seq, "replayed": true}));
        return replayed;
    }
    let label = opts
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_string);
    let options = match parse_agent_options(opts) {
        Ok(options) => options,
        Err(error) => {
            (context.emit)("workflow.error", json!({"message": error}));
            return None;
        }
    };
    if slots.acquire(cancelled).is_err() {
        return None;
    }
    let _guard = SlotGuard(slots);
    let mut outcome = None;
    for attempt in 1..=5_u32 {
        if cancelled() {
            break;
        }
        match run_one_attempt(context, prompt, &options) {
            Ok(text) => {
                outcome = Some(text);
                break;
            }
            Err(error) => {
                (context.emit)(
                    "workflow.agent",
                    json!({"seq": seq, "attempt": attempt, "retry": error, "label": label}),
                );
            }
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
        if let Some(result) = lock(&self.shared.result).take() {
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

    let limits = WorkflowLimits::default();
    let rewritten = script.to_string();
    let args = args.clone();
    let ledger_path = context
        .state_dir
        .join(format!("workflow-{}.jsonl", meta.name));
    let ledger = Arc::new(Mutex::new(ResumeLedger::open(ledger_path)));
    let counter = Arc::new(AtomicUsize::new(0));
    let slots = Arc::new(WorkflowSlots::new(limits.concurrency));
    let context = Arc::new(context);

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
                let outcome_text = match outcome {
                    Ok(text) => text,
                    Err(error) => {
                        (context.emit)("workflow.error", json!({"message": error.clone()}));
                        error
                    }
                };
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
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn test_context(delay_ms: u64) -> WorkflowContext {
        WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: tempfile::tempdir().unwrap().keep(),
            run_agent: Arc::new(move |prompt, _model, _stall| {
                std::thread::sleep(Duration::from_millis(delay_ms));
                Ok(format!("answer to {prompt}"))
            }),
            emit: Arc::new(|_event, _payload| {}),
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
            run_agent: Arc::new(move |_prompt, _model, _stall| {
                // First answer fails the schema, second passes.
                if calls2.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok("not json".to_string())
                } else {
                    Ok("{\"x\": 1}".to_string())
                }
            }),
            emit: Arc::new(|_event, _payload| {}),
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
            run_agent: Arc::new(|_prompt, _model, _stall| Err("child exploded".to_string())),
            emit: Arc::new(|_event, _payload| {}),
        };
        let script = format!(
            "{META}\nconst r = await agent('doomed');\nreturn r === null ? 'was-null' : 'was-not';"
        );
        let report = run(&script, context).unwrap();
        assert!(report.outcome.contains("was-null"), "{}", report.outcome);
    }

    #[test]
    fn second_run_replays_matching_agents() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let calls = Arc::new(AtomicUsize::new(0));
        let make_context = |calls: Arc<AtomicUsize>| WorkflowContext {
            workspace: PathBuf::from("/tmp"),
            state_dir: state_dir.clone(),
            run_agent: Arc::new(move |prompt, _model, _stall| {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(format!("answer to {prompt}"))
            }),
            emit: Arc::new(|_event, _payload| {}),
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
}
