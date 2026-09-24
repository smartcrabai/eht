//! The jcode subprocess driver — EHT's single Provider (ADR-0011).
//!
//! One turn is one `jcode run --ndjson` child. The child is driven on its own
//! thread with its own current-thread tokio runtime and reports
//! progress through a plain [`std::sync::mpsc`] channel, so `EhtApp` can
//! consume a turn without being async itself.
//!
//! Every invocation (turn and probe alike) inherits the ambient environment,
//! so jcode resolves its own home exactly as it would for an interactive
//! session and the user's normal `jcode login` credentials apply.

use std::io;
use std::path::PathBuf;
use std::process::Stdio;
#[cfg(test)]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Instant;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram};
use tracing::Instrument;

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;

use crate::event::{JcodeEvent, StreamChunk, TurnAccumulator};
use crate::plan_mode::PLAN_MODE_DISABLED_TOOLS;
use crate::types::{AUTO_PROVIDER, ReasoningEffort};

/// Override for the `jcode` executable, for tests and non-`PATH` installs.
const BINARY_ENV: &str = "EHT_JCODE_BINARY";

/// Default executable name.
const DEFAULT_BINARY: &str = "jcode";

/// jcode's `run --ndjson` event stream and its per-server MCP `timeout_secs`
/// are compatibility boundaries: anything older cannot drive EHT at all, so
/// this is a hard floor rather than a warning.
const MIN_JCODE_VERSION: (u64, u64, u64) = (0, 84, 0);

/// Prompts travel as a single argv element, so anything past `MAX_ARG_STRLEN`
/// (131072) fails `execve` with `E2BIG`. Reject early with a clear message.
pub const MAX_PROMPT_BYTES: usize = 120 * 1024;

/// One NDJSON line cannot legitimately exceed this; an oversized line is a hard
/// error, never a silently clipped (and therefore mis-parsed) event.
pub const MAX_EVENT_LINE_BYTES: usize = 1024 * 1024;

/// Tail of the child's stderr kept for diagnostics.
pub const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;

/// Terminal message when the user interrupts a turn.
const INTERRUPTED: &str = "the jcode run was interrupted";

/// Everything one turn needs to start a `jcode run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JcodeRun {
    /// Prompt, sent as a single argv element.
    pub prompt: String,
    /// Workspace directory, passed as `-C`.
    pub cwd: PathBuf,
    /// jcode provider id; `None` or `"auto"` lets jcode choose (no `-p`).
    pub provider: Option<String>,
    /// Model id for this turn; re-read per turn by jcode.
    pub model: Option<String>,
    /// jcode session id to `--resume`.
    pub resume: Option<String>,
    /// Plan mode: minimal tool profile plus an explicit mutation denylist.
    pub plan_mode: bool,
    /// Enable `OpenAI` priority processing for this child only.
    pub fast_mode: bool,
    /// Optional explicit provider reasoning effort for this child only.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Unix socket the MCP bridge child dials back on (ADR-0012).
    pub tool_socket: PathBuf,
}

/// One provider as reported by `jcode auth status --json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    /// jcode's provider id, used verbatim as EHT's `ProviderId`.
    pub id: String,
    /// Human label; falls back to the id when jcode omits one.
    pub display_name: String,
    /// jcode's own status literal (`available`, `not_configured`, …).
    pub status: String,
    /// Whether a turn can actually run through this provider.
    pub available: bool,
}

/// The `jcode` executable to run: `EHT_JCODE_BINARY` or `jcode` on `PATH`.
#[must_use]
pub fn binary() -> String {
    std::env::var_os(BINARY_ENV)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| DEFAULT_BINARY.to_string())
}

/// argv for one turn, in the exact order jcode 0.84.0 expects.
///
/// `-p` is omitted for the `auto` provider: jcode has no `auto` provider id of
/// its own, `auto` is EHT's name for "let jcode pick an authenticated one".
#[must_use]
pub fn build_args(run: &JcodeRun) -> Vec<String> {
    let mut args = vec![
        "--no-update".to_string(),
        "run".to_string(),
        "--ndjson".to_string(),
        "--quiet".to_string(),
        "--no-selfdev".to_string(),
    ];
    if let Some(provider) = run
        .provider
        .as_deref()
        .filter(|provider| !provider.is_empty() && *provider != AUTO_PROVIDER)
    {
        args.push("-p".to_string());
        args.push(provider.to_string());
    }
    if let Some(model) = run.model.as_deref().filter(|model| !model.is_empty()) {
        args.push("-m".to_string());
        args.push(model.to_string());
    }
    if let Some(resume) = run.resume.as_deref().filter(|resume| !resume.is_empty()) {
        args.push("--resume".to_string());
        args.push(resume.to_string());
    }
    if run.plan_mode {
        // ADR-0004: jcode has no native plan mode, so plan mode is the minimal
        // tool profile plus an explicit denylist of every mutating tool.
        args.push("--tool-profile".to_string());
        args.push("minimal".to_string());
        args.push("--disabled-tools".to_string());
        args.push(PLAN_MODE_DISABLED_TOOLS.join(","));
    }
    args.push("-C".to_string());
    args.push(run.cwd.display().to_string());
    args.push(run.prompt.clone());
    args
}

/// Reject an oversized prompt before `execve` turns it into a bare `E2BIG`.
fn check_prompt(prompt: &str) -> Result<()> {
    let len = prompt.len();
    if len > MAX_PROMPT_BYTES {
        bail!("the prompt is {len} bytes, exceeding the {MAX_PROMPT_BYTES}-byte limit");
    }
    Ok(())
}

/// The turn's child process, fully wired.
fn build_command(run: &JcodeRun) -> Command {
    let mut command = Command::new(binary());
    #[cfg(unix)]
    // Own process group so an interrupt can take down the grandchildren jcode's
    // bash tool spawned, not just jcode itself.
    command.process_group(0);
    command
        .args(build_args(run))
        .env("JCODE_NO_TELEMETRY", "1")
        .env("EHT_TOOL_SOCKET", &run.tool_socket)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Session preferences always override inherited values for this child.
    command.env(
        "JCODE_OPENAI_SERVICE_TIER",
        if run.fast_mode { "priority" } else { "off" },
    );
    if let Some(effort) = run.reasoning_effort {
        // jcode reads these provider-specific overrides without changing the
        // parent's environment or shared config.
        command.env("JCODE_OPENAI_REASONING_EFFORT", effort.as_str());
        command.env("JCODE_ANTHROPIC_REASONING_EFFORT", effort.as_str());
    }
    command
}

/// Shared state between the caller's [`RunHandle`] and the driving thread.
#[derive(Debug)]
struct RunState {
    /// The child's pid while it is alive; `None` once reaped, so a second
    /// `cancel()` cannot signal a recycled pid.
    pid: Mutex<Option<u32>>,
    /// Set by `cancel()`; also covers a cancel that lands before the spawn.
    cancelled: AtomicBool,
    /// Wakes the driving thread out of its reads/waits.
    cancel: Notify,
    /// Set once the child is reaped and the terminal chunk is sent.
    finished: Mutex<bool>,
    /// Signals `finished` to [`RunHandle::join`].
    finished_signal: Condvar,
}

impl RunState {
    fn set_pid(&self, pid: Option<u32>) {
        *self
            .pid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pid;
    }

    fn pid(&self) -> Option<u32> {
        *self
            .pid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Completes as soon as the run is cancelled, now or later.
    async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        self.cancel.notified().await;
    }

    fn finish(&self) {
        let mut finished = self
            .finished
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *finished = true;
        drop(finished);
        self.finished_signal.notify_all();
    }
}

/// Control surface for a running turn.
///
/// Cheap to clone and safe to share behind an `Arc`; every clone addresses the
/// same child.
#[derive(Clone, Debug)]
pub struct RunHandle {
    state: Arc<RunState>,
}

impl RunHandle {
    /// Kill the turn, including everything jcode's own tools spawned.
    ///
    /// Signals the child's whole process group, so a `cargo`/`npm` grandchild
    /// cannot survive the interrupt and keep writing into the workspace.
    /// Idempotent: calling it twice, or after the run finished, does nothing.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        if let Some(pid) = self.state.pid().and_then(|pid| i32::try_from(pid).ok()) {
            // SAFETY: signals only the process group of our own child, which
            // `build_command` created with `process_group(0)`.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
        // Wake the driver so it reaps the child even if the signal was a no-op.
        self.state.cancel.notify_one();
    }

    /// Block until the turn's terminal chunk has been sent.
    pub fn join(&self) {
        let mut finished = self
            .state
            .finished
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*finished {
            finished = self
                .state
                .finished_signal
                .wait(finished)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Whether the turn was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.state.is_cancelled()
    }
}

/// Start one turn and stream its progress.
///
/// The returned receiver yields at most one [`StreamChunk::Session`], any
/// number of [`StreamChunk::Delta`]s and exactly one terminal
/// [`StreamChunk::Done`]/[`StreamChunk::Error`] before it closes.
///
/// # Errors
///
/// Returns an error when the prompt exceeds [`MAX_PROMPT_BYTES`] or the driving
/// thread cannot be started. A failure to spawn jcode itself is reported as the
/// run's terminal [`StreamChunk::Error`], since by then the turn exists.
pub fn spawn_run(run: JcodeRun) -> Result<(RunHandle, Receiver<StreamChunk>)> {
    check_prompt(&run.prompt)?;
    let state = Arc::new(RunState {
        pid: Mutex::new(None),
        cancelled: AtomicBool::new(false),
        cancel: Notify::new(),
        finished: Mutex::new(false),
        finished_signal: Condvar::new(),
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let thread_state = Arc::clone(&state);
    // The caller's span (the app's `turn` span) must follow the turn onto the
    // driver thread so every child event attaches to it.
    let parent = tracing::Span::current();
    std::thread::Builder::new()
        .name("jcode-run".to_string())
        .spawn(move || parent.in_scope(|| drive(run, &thread_state, &tx)))
        .context("could not start the jcode driver thread")?;
    #[cfg(test)]
    invoke_spawn_run_hook();
    Ok((RunHandle { state }, rx))
}

#[cfg(test)]
/// Test-only hook for synchronously exercising work that can race the caller
/// between driver-thread creation and `spawn_run` returning.
pub fn set_spawn_run_hook(hook: Option<Arc<dyn Fn() + Send + Sync>>) {
    *SPAWN_RUN_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
}

#[cfg(test)]
type SpawnRunHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
static SPAWN_RUN_HOOK: OnceLock<Mutex<Option<SpawnRunHook>>> = OnceLock::new();

#[cfg(test)]
static TEST_PROCESS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[cfg(test)]
/// Serialize tests that touch process-global environment or the spawn hook.
pub(crate) fn test_process_lock() -> std::sync::MutexGuard<'static, ()> {
    TEST_PROCESS_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
/// Restores the binary override when a test exits, including by panic.
pub(crate) struct TestEnvGuard {
    previous_binary: Option<std::ffi::OsString>,
}

#[cfg(test)]
impl TestEnvGuard {
    pub(crate) fn set_binary(binary: &str) -> Self {
        let previous_binary = std::env::var_os(BINARY_ENV);
        // SAFETY: callers hold `test_process_lock`, so no other test observes
        // the temporary process-global override.
        unsafe {
            std::env::set_var(BINARY_ENV, binary);
        }
        Self { previous_binary }
    }
}

#[cfg(test)]
impl Drop for TestEnvGuard {
    fn drop(&mut self) {
        // SAFETY: the guard is only used while its owning test holds
        // `test_process_lock`.
        unsafe {
            match &self.previous_binary {
                Some(binary) => std::env::set_var(BINARY_ENV, binary),
                None => std::env::remove_var(BINARY_ENV),
            }
        }
    }
}

#[cfg(test)]
fn invoke_spawn_run_hook() {
    let hook = SPAWN_RUN_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(hook) = hook {
        hook();
    }
}

/// Turn metrics, created once against the global meter provider.
static TURN_COUNT: LazyLock<Counter<u64>> = LazyLock::new(|| {
    opentelemetry::global::meter("eht")
        .u64_counter("eht.turn.count")
        .with_description("Completed jcode turns")
        .build()
});

static TURN_DURATION: LazyLock<Histogram<f64>> = LazyLock::new(|| {
    opentelemetry::global::meter("eht")
        .f64_histogram("eht.turn.duration")
        .with_unit("s")
        .with_boundaries(vec![
            1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0,
        ])
        .with_description("Wall time of one jcode turn")
        .build()
});

/// Thread body: one current-thread runtime per turn, then the terminal chunk.
fn drive(run: JcodeRun, state: &RunState, tx: &Sender<StreamChunk>) {
    let provider = run
        .provider
        .clone()
        .unwrap_or_else(|| AUTO_PROVIDER.to_string());
    let span = tracing::info_span!(
        "jcode.run",
        provider = %provider,
        model = run.model.as_deref().unwrap_or(""),
        plan_mode = run.plan_mode,
        resume = run.resume.is_some(),
        pid = tracing::field::Empty,
        outcome = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
    );
    let started = Instant::now();
    let terminal = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(run_child(run, state, tx).instrument(span.clone())),
        Err(error) => StreamChunk::Error(format!("could not start the jcode runtime: {error}")),
    };
    let outcome = match &terminal {
        StreamChunk::Error(message) if message == INTERRUPTED || state.is_cancelled() => {
            "interrupted"
        }
        StreamChunk::Error(_) => "error",
        _ => "ok",
    };
    let elapsed = started.elapsed().as_secs_f64();
    span.record("outcome", outcome);
    if outcome == "error" {
        // tracing-opentelemetry maps this field onto the OTel span status.
        span.record("otel.status_code", "ERROR");
    }
    span.in_scope(|| match &terminal {
        StreamChunk::Error(message) if outcome == "error" => {
            tracing::warn!(error = %message, duration_s = elapsed, "jcode turn failed");
        }
        _ => tracing::info!(outcome, duration_s = elapsed, "jcode turn finished"),
    });
    let attrs = [
        KeyValue::new("provider", provider),
        KeyValue::new("outcome", outcome),
    ];
    TURN_COUNT.add(1, &attrs);
    TURN_DURATION.record(elapsed, &attrs);
    state.set_pid(None);
    state.finish();
    // A dropped receiver (webview gone) is not an error worth reporting.
    let _ = tx.send(terminal);
}

/// Drive the child to completion and resolve the turn's terminal chunk.
async fn run_child(run: JcodeRun, state: &RunState, tx: &Sender<StreamChunk>) -> StreamChunk {
    if state.is_cancelled() {
        return StreamChunk::Error(INTERRUPTED.to_string());
    }
    let mut child = match build_command(&run).spawn() {
        Ok(child) => child,
        Err(error) => {
            return StreamChunk::Error(format!("could not start `{}`: {error}", binary()));
        }
    };
    tracing::Span::current().record("pid", child.id());
    tracing::debug!(program = %binary(), pid = child.id(), "jcode spawned");
    state.set_pid(child.id());
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        terminate_child(&mut child).await;
        return StreamChunk::Error("jcode stdio was not piped".to_string());
    };
    let stderr_reader = tokio::spawn(read_stderr(stderr).in_current_span());

    let mut cancelled = false;
    let pumped = tokio::select! {
        outcome = pump_stdout(stdout, tx) => Some(outcome),
        () = state.cancelled() => { cancelled = true; None }
    };
    // Reaping matters beyond hygiene: jcode flushes
    // `<jcode home>/sessions/<id>.json` on exit and `--resume` needs that file.
    let status = if cancelled {
        terminate_child(&mut child).await;
        None
    } else {
        tokio::select! {
            status = child.wait() => status.ok(),
            () = state.cancelled() => {
                cancelled = true;
                terminate_child(&mut child).await;
                None
            }
        }
    };
    state.set_pid(None);
    // A join error or a read error both mean "no diagnostics", not a failure.
    let stderr_tail = stderr_reader
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    if cancelled {
        return StreamChunk::Error(INTERRUPTED.to_string());
    }
    let outcome = match pumped {
        Some(Ok(outcome)) => outcome,
        Some(Err(error)) => {
            return StreamChunk::Error(format!("reading jcode output failed: {error}"));
        }
        None => return StreamChunk::Error(INTERRUPTED.to_string()),
    };
    // jcode's own error event is the most specific diagnosis available; an exit
    // code only matters when nothing on the stream explained the failure.
    if let Some(StreamChunk::Error(message)) = &outcome.terminal {
        return StreamChunk::Error(message.clone());
    }
    let failed = status.is_none_or(|status| !status.success());
    if failed {
        let detail = match status {
            Some(status) => format!("jcode exited with {status}"),
            None => "jcode exited abnormally".to_string(),
        };
        let tail = if stderr_tail.is_empty() {
            String::new()
        } else {
            format!(": {stderr_tail}")
        };
        return StreamChunk::Error(format!("{detail}{tail}"));
    }
    match outcome.terminal {
        Some(terminal) => terminal,
        None => StreamChunk::Done(outcome.text.unwrap_or_default()),
    }
}

/// What reading the child's stdout produced.
#[derive(Debug, Default, PartialEq, Eq)]
struct StdoutOutcome {
    /// Terminal chunk seen on the stream, if any.
    terminal: Option<StreamChunk>,
    /// Turn text folded from the stream, for a stream that ended without one.
    text: Option<String>,
}

/// Read NDJSON events, forwarding deltas and folding the turn text.
///
/// Reading continues to EOF even after a terminal event so the child can finish
/// writing and exit on its own.
async fn pump_stdout<R>(reader: R, tx: &Sender<StreamChunk>) -> io::Result<StdoutOutcome>
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut accumulator = TurnAccumulator::new();
    let mut saw_session = false;
    let mut terminal: Option<StreamChunk> = None;
    while let Some(line) = read_line_capped(&mut reader, MAX_EVENT_LINE_BYTES).await? {
        if line.truncated {
            tracing::warn!(
                limit = MAX_EVENT_LINE_BYTES,
                "jcode NDJSON line exceeded limit"
            );
            if terminal.is_none() {
                terminal = Some(StreamChunk::Error(format!(
                    "a jcode NDJSON line exceeded the {MAX_EVENT_LINE_BYTES}-byte limit"
                )));
            }
            continue;
        }
        // jcode's `--quiet` stream is pure NDJSON, but a stray banner line must
        // not abort a turn.
        let Ok(event) = serde_json::from_str::<JcodeEvent>(line.text.trim()) else {
            // Only the length: the line may carry model output.
            if !line.text.trim().is_empty() {
                tracing::warn!(
                    bytes = line.text.len(),
                    "skipping unparseable jcode NDJSON line"
                );
            }
            continue;
        };
        if !saw_session && let Some(id) = event.session_id.as_deref().filter(|id| !id.is_empty()) {
            saw_session = true;
            tracing::debug!(jcode_session = id, "jcode session id received");
            let _ = tx.send(StreamChunk::Session(id.to_string()));
        }
        if terminal.is_some() {
            continue;
        }
        match accumulator.push(&event) {
            Some(chunk @ (StreamChunk::Done(_) | StreamChunk::Error(_))) => {
                terminal = Some(chunk);
            }
            Some(chunk) => {
                let _ = tx.send(chunk);
            }
            None => {}
        }
    }
    Ok(StdoutOutcome {
        terminal,
        text: accumulator.finish(),
    })
}

/// Keep only the last [`MAX_DIAGNOSTIC_BYTES`] of stderr.
async fn read_stderr<R>(mut reader: R) -> io::Result<String>
where
    R: AsyncRead + Unpin,
{
    let mut tail = Vec::with_capacity(MAX_DIAGNOSTIC_BYTES);
    let mut buffer = [0_u8; 8192];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        for line in String::from_utf8_lossy(&buffer[..count]).lines() {
            let line = line.trim();
            if !line.is_empty() {
                tracing::debug!(target: "eht::jcode::stderr", "{line}");
            }
        }
        tail.extend_from_slice(&buffer[..count]);
        if tail.len() > MAX_DIAGNOSTIC_BYTES {
            let start = tail.len() - MAX_DIAGNOSTIC_BYTES;
            tail.drain(..start);
        }
    }
    Ok(String::from_utf8_lossy(&tail).trim().to_string())
}

/// One line read with a byte cap.
#[derive(Debug)]
struct ReadLine {
    /// The line without its trailing newline handling — as read.
    text: String,
    /// Whether the cap dropped bytes; the line must then be rejected.
    truncated: bool,
}

/// Read one `\n`-terminated line, consuming but discarding anything past
/// `max_bytes` so the stream stays aligned on the next line.
async fn read_line_capped<R>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> io::Result<Option<ReadLine>>
where
    R: AsyncRead + Unpin,
{
    let mut line = Vec::new();
    let mut saw_bytes = false;
    let mut truncated = false;
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            break;
        }
        saw_bytes = true;
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(buffer.len(), |position| position + 1);
        let keep = max_bytes.saturating_sub(line.len()).min(take);
        truncated |= keep < take;
        line.extend_from_slice(&buffer[..keep]);
        reader.consume(take);
        if newline.is_some() {
            break;
        }
    }
    if !saw_bytes {
        return Ok(None);
    }
    Ok(Some(ReadLine {
        text: String::from_utf8_lossy(&line).into_owned(),
        truncated,
    }))
}

/// Kill the child's process group, then reap it.
async fn terminate_child(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: signals only our own child's process group.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// A short `jcode` probe, with auto-update and telemetry off.
fn probe(args: &[&str]) -> io::Result<std::process::Output> {
    std::process::Command::new(binary())
        .arg("--no-update")
        .args(args)
        .env("JCODE_NO_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
}

/// Tail of a failed probe's stderr, so jcode's own diagnosis is not swallowed.
fn probe_detail(output: &std::process::Output) -> String {
    let status = match output.status.code() {
        Some(code) => format!("exit status {code}"),
        None => "terminated by a signal".to_string(),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        status
    } else {
        let start = lines.len().saturating_sub(5);
        format!("{status}; stderr: {}", lines[start..].join(" / "))
    }
}

/// Verify the installed jcode is new enough, returning its reported version.
///
/// # Errors
///
/// Returns an error when `jcode` cannot be run, reports no readable version, or
/// is older than [`MIN_JCODE_VERSION`].
pub fn check_version() -> Result<String> {
    let required = format_version(MIN_JCODE_VERSION);
    let output = probe(&["version", "--json"]).with_context(|| {
        format!(
            "EHT needs the `{}` CLI; running `{} version --json` failed",
            binary(),
            binary()
        )
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let semver = serde_json::from_str::<serde_json::Value>(stdout.trim())
        .ok()
        .as_ref()
        .and_then(|value| value.get("semver"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow!(
                "could not read a version from `{} version --json` ({}); EHT requires jcode {required} or newer",
                binary(),
                probe_detail(&output)
            )
        })?;
    let parsed = parse_version(&semver).ok_or_else(|| {
        anyhow!(
            "`{} version --json` reported an unparseable version '{semver}'; EHT requires jcode {required} or newer",
            binary()
        )
    })?;
    if parsed < MIN_JCODE_VERSION {
        bail!(
            "jcode {semver} is too old for EHT, which requires {required} or newer \
             (its `run --ndjson` event stream and per-server MCP `timeout_secs` are \
             compatibility boundaries); upgrade jcode and restart EHT"
        );
    }
    Ok(semver)
}

/// Leading `major.minor.patch`, ignoring any pre-release/build suffix.
fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text
        .trim()
        .trim_start_matches('v')
        .split(['-', '+', ' '])
        .next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn format_version((major, minor, patch): (u64, u64, u64)) -> String {
    format!("{major}.{minor}.{patch}")
}

/// Providers jcode knows about, with their credential state.
///
/// # Errors
///
/// Returns an error when `jcode auth status --json` cannot be run or its output
/// cannot be read.
pub fn auth_status() -> Result<Vec<ProviderStatus>> {
    let output = probe(&["auth", "status", "--json"]).with_context(|| {
        format!(
            "EHT needs the `{}` CLI; running `{} auth status --json` failed",
            binary(),
            binary()
        )
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_auth_status(&stdout).ok_or_else(|| {
        anyhow!(
            "could not read authentication status from `{} auth status --json` ({})",
            binary(),
            probe_detail(&output)
        )
    })
}

/// Parse `{any_available, providers:[{id, display_name, status, method}]}`.
///
/// `any_available` is required: its presence is what distinguishes jcode's auth
/// payload from arbitrary JSON on stdout. The flag itself is not a gate —
/// jcode reports it `false` for a custom `openai-compatible` profile while
/// still listing that provider as available and running turns through it.
fn parse_auth_status(stdout: &str) -> Option<Vec<ProviderStatus>> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    value.get("any_available")?.as_bool()?;
    let providers = value
        .get("providers")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let id = entry.get("id").and_then(serde_json::Value::as_str)?;
                    let status = entry
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    let display_name = entry
                        .get("display_name")
                        .and_then(serde_json::Value::as_str)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(id);
                    Some(ProviderStatus {
                        id: id.to_string(),
                        display_name: display_name.to_string(),
                        status: status.to_string(),
                        available: is_available(status),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(providers)
}

/// A provider is usable unless jcode says its credentials are missing or stale.
fn is_available(status: &str) -> bool {
    !matches!(status.trim(), "not_configured" | "expired")
}

/// The jcode home EHT's runs will resolve to: `$JCODE_HOME` when set and
/// non-empty, else `~/.jcode`.
///
/// # Errors
///
/// Returns an error when neither `JCODE_HOME` nor a home directory resolves.
pub(crate) fn home() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("JCODE_HOME")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    Ok(home::home_dir()
        .context("could not resolve the home directory")?
        .join(".jcode"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::types::VisibilityCategory;

    fn run() -> JcodeRun {
        JcodeRun {
            prompt: "hello".to_string(),
            cwd: PathBuf::from("/work/repo"),
            provider: Some("claude".to_string()),
            model: None,
            resume: None,
            plan_mode: false,
            fast_mode: false,
            reasoning_effort: None,
            tool_socket: PathBuf::from("/tmp/eht.sock"),
        }
    }

    #[test]
    fn a_default_turn_builds_the_exact_argv() {
        assert_eq!(
            build_args(&run()),
            vec![
                "--no-update",
                "run",
                "--ndjson",
                "--quiet",
                "--no-selfdev",
                "-p",
                "claude",
                "-C",
                "/work/repo",
                "hello",
            ]
        );
    }

    /// `auto` is EHT's name for "let jcode pick"; jcode has no such provider id.
    #[test]
    fn the_auto_provider_omits_the_provider_flag() {
        for provider in [Some(AUTO_PROVIDER.to_string()), None, Some(String::new())] {
            let args = build_args(&JcodeRun { provider, ..run() });
            assert!(!args.contains(&"-p".to_string()), "got {args:?}");
        }
    }

    #[test]
    fn model_and_resume_precede_the_workspace_and_prompt() {
        let args = build_args(&JcodeRun {
            model: Some("sonnet".to_string()),
            resume: Some("sess-1".to_string()),
            ..run()
        });
        assert_eq!(
            args,
            vec![
                "--no-update",
                "run",
                "--ndjson",
                "--quiet",
                "--no-selfdev",
                "-p",
                "claude",
                "-m",
                "sonnet",
                "--resume",
                "sess-1",
                "-C",
                "/work/repo",
                "hello",
            ]
        );
    }

    #[test]
    fn plan_mode_adds_the_minimal_profile_and_the_mutation_denylist() {
        let args = build_args(&JcodeRun {
            plan_mode: true,
            ..run()
        });
        let profile = args.iter().position(|arg| arg == "--tool-profile").unwrap();
        assert_eq!(args[profile + 1], "minimal");
        let disabled = args
            .iter()
            .position(|arg| arg == "--disabled-tools")
            .unwrap();
        assert_eq!(
            args[disabled + 1],
            "bash,write,edit,multiedit,apply_patch,patch"
        );
        // Still last, in order.
        assert_eq!(args[args.len() - 3], "-C");
        assert_eq!(args[args.len() - 1], "hello");
    }

    #[test]
    fn a_prompt_at_the_limit_is_accepted_and_one_byte_more_is_rejected() {
        let _process_lock = test_process_lock();
        let at_limit = "x".repeat(MAX_PROMPT_BYTES);
        check_prompt(&at_limit).unwrap();
        let over = "x".repeat(MAX_PROMPT_BYTES + 1);
        // spawn_run must reject before it ever touches a process.
        let error = spawn_run(JcodeRun {
            prompt: over,
            ..run()
        })
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
        assert!(
            error.contains(&(MAX_PROMPT_BYTES + 1).to_string())
                && error.contains(&MAX_PROMPT_BYTES.to_string()),
            "the error must name both sizes, got {error}"
        );
    }

    /// Drive `pump_stdout` over an in-memory stream: no `jcode` binary needed.
    fn pump(stream: &str) -> (Vec<StreamChunk>, StdoutOutcome) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let outcome = runtime
            .block_on(pump_stdout(stream.as_bytes(), &tx))
            .unwrap();
        drop(tx);
        (rx.into_iter().collect(), outcome)
    }

    #[test]
    fn the_stream_emits_the_session_once_then_deltas_then_the_turn_text() {
        let (chunks, outcome) = pump(concat!(
            r#"{"type":"start","session_id":"sess-9","model":"m"}"#,
            "\n",
            r#"{"type":"text_delta","text":"hi "}"#,
            "\n",
            r#"{"type":"reasoning_delta","delta":"hmm"}"#,
            "\n",
            r#"{"type":"text_delta","text":"there"}"#,
            "\n",
            r#"{"type":"message_end","stop_reason":"stop"}"#,
            "\n",
            r#"{"type":"done","text":"hi there","session_id":"sess-9"}"#,
            "\n",
        ));
        assert_eq!(
            chunks,
            vec![
                StreamChunk::Session("sess-9".into()),
                StreamChunk::Delta {
                    category: VisibilityCategory::UserOutput,
                    text: "hi ".into(),
                },
                StreamChunk::Delta {
                    category: VisibilityCategory::Thought,
                    text: "hmm".into(),
                },
                StreamChunk::Delta {
                    category: VisibilityCategory::UserOutput,
                    text: "there".into(),
                },
            ],
            "the terminal chunk is returned, not streamed",
        );
        assert_eq!(outcome.terminal, Some(StreamChunk::Done("hi there".into())));
    }

    #[test]
    fn an_oversized_line_is_rejected_and_the_stream_stays_aligned() {
        let huge = "y".repeat(MAX_EVENT_LINE_BYTES + 10);
        let stream = format!(
            "{{\"type\":\"text_delta\",\"text\":\"{huge}\"}}\n{}\n",
            r#"{"type":"done","text":"ignored"}"#
        );
        let (_, outcome) = pump(&stream);
        let Some(StreamChunk::Error(message)) = outcome.terminal else {
            panic!("expected a terminal error, got {outcome:?}");
        };
        assert!(
            message.contains(&MAX_EVENT_LINE_BYTES.to_string()),
            "got {message}"
        );
    }

    #[test]
    fn a_stream_without_a_done_event_still_yields_the_folded_text() {
        let (_, outcome) = pump(concat!(
            "garbage not json\n",
            r#"{"type":"text_delta","text":"orphan"}"#,
            "\n",
        ));
        assert_eq!(outcome.terminal, None);
        assert_eq!(outcome.text.as_deref(), Some("orphan"));
    }

    #[test]
    fn a_trailing_line_without_a_newline_is_still_parsed() {
        let (_, outcome) = pump(r#"{"type":"done","text":"last"}"#);
        assert_eq!(outcome.terminal, Some(StreamChunk::Done("last".into())));
    }

    #[test]
    fn version_parsing_tolerates_prefixes_and_suffixes() {
        assert_eq!(parse_version("0.84.0"), Some((0, 84, 0)));
        assert_eq!(parse_version("v0.84.1-rc.2"), Some((0, 84, 1)));
        assert_eq!(parse_version("1.0"), Some((1, 0, 0)));
        assert_eq!(parse_version("nope"), None);
        assert!(parse_version("0.83.9").unwrap() < MIN_JCODE_VERSION);
        assert!(parse_version("0.84.0").unwrap() >= MIN_JCODE_VERSION);
    }

    #[test]
    fn auth_status_maps_providers_and_treats_expired_as_unavailable() {
        let parsed = parse_auth_status(
            r#"{"any_available":true,"providers":[
                 {"id":"claude","display_name":"Claude","status":"available","method":"oauth"},
                 {"id":"openai","status":"not_configured"},
                 {"id":"copilot","display_name":"Copilot","status":"expired"}]}"#,
        )
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                ProviderStatus {
                    id: "claude".into(),
                    display_name: "Claude".into(),
                    status: "available".into(),
                    available: true,
                },
                ProviderStatus {
                    id: "openai".into(),
                    display_name: "openai".into(),
                    status: "not_configured".into(),
                    available: false,
                },
                ProviderStatus {
                    id: "copilot".into(),
                    display_name: "Copilot".into(),
                    status: "expired".into(),
                    available: false,
                },
            ]
        );
    }

    /// A custom profile keeps `any_available` false while still being usable,
    /// so the flag must not filter the list.
    #[test]
    fn a_custom_profile_survives_any_available_false() {
        let parsed = parse_auth_status(
            r#"{"any_available":false,"providers":[{"id":"openai-compatible","status":"available"}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].available);
    }

    #[test]
    fn non_auth_json_is_not_mistaken_for_an_empty_provider_list() {
        assert!(parse_auth_status("not json").is_none());
        assert!(parse_auth_status(r#"{"semver":"0.84.0"}"#).is_none());
        assert_eq!(
            parse_auth_status(r#"{"any_available":false}"#),
            Some(vec![])
        );
    }
}
