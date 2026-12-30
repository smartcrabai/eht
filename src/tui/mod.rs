//! Terminal UI over [`EhtApp`] (ADR-0016).
//!
//! `EhtApp` push events arrive on a channel and are folded into the
//! [`model::Model`]; key presses become [`model::Action`]s that run on worker
//! threads, because several backend calls block (the auth probe, cancellation).

mod auth_worker;
mod choices;
pub mod composer;
mod files;
#[cfg(all(test, unix))]
mod login_tests;
pub mod model;
mod output;
pub mod view;

use std::io::{self, BufRead as _, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::Result;
use base64::prelude::{BASE64_STANDARD, Engine as _};
use ratatui::DefaultTerminal;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyboardEnhancementFlags, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use serde_json::{Value, json};

use crate::app::{EhtApp, EventSink};
use crate::mcp;
use crate::types::ReasoningEffort;
use auth_worker::AuthWorkers;
use model::{Action, McpAction, Model};

/// Whether `terminal-browser` is on `PATH`; checked once.
fn browser_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::env::var_os("PATH").is_some_and(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join("terminal-browser");
                candidate.is_file() && is_executable(&candidate)
            })
        })
    })
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &std::path::Path) -> bool {
    path.exists()
}

/// Open `url` in a split terminal-browser pane; failures are silent because
/// the bottom dock remains the working fallback.
fn spawn_browser(url: &str) {
    if !browser_available() {
        return;
    }
    let _ = std::process::Command::new("terminal-browser")
        .args(["open", url, "--split", "right"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Frame of the UI channel: an `EhtApp` event name and its payload, or one of
/// the TUI's own `tui.*` events.
type Frame = (String, Value);

const TICK: Duration = Duration::from_millis(50);
const SPINNER_TICK: Duration = Duration::from_millis(100);
/// Terminal events handled before the next redraw, so that a fast wheel or a
/// long unbracketed paste does not cost one frame per event.
const MAX_EVENTS_PER_FRAME: usize = 256;
/// Transcript rows per wheel step.
const WHEEL_ROWS: i16 = 3;

/// Forwards `EhtApp` push events to the UI thread.
pub struct ChannelSink(Sender<Frame>);

impl EventSink for ChannelSink {
    fn emit(&self, event: &str, payload: Value) {
        // A closed channel means the UI is gone; the turn must still finish.
        let _ = self.0.send((event.to_string(), payload));
    }
}

/// The UI channel: hand the sink to `EhtApp::new`, the receiver to [`run`].
#[must_use]
pub fn channel_sink() -> (Arc<ChannelSink>, Sender<Frame>, Receiver<Frame>) {
    let (tx, rx) = channel();
    (Arc::new(ChannelSink(tx.clone())), tx, rx)
}

/// What the UI does about a session at startup (ADR-0016): Claude Code style,
/// a session exists the moment the UI opens — no `/new` needed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Startup {
    /// Create a fresh session on the auto provider.
    New,
    /// Resume the most recent session of the workspace; falls back to `New`.
    Continue,
    /// Resume this session id.
    Resume(String),
    /// Bare `--resume`: list the workspace's sessions on stdout and exit.
    ListAndExit,
}

/// Switch on the terminal modes ratatui does not manage. Terminals without the
/// keyboard protocol ignore the request and keep reporting Shift-Enter as Enter.
fn enter_modes(out: &mut impl Write) -> io::Result<()> {
    execute!(
        out,
        EnableMouseCapture,
        EnableBracketedPaste,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
}

/// Undo [`enter_modes`]. Must run before the alternate screen closes, because
/// terminals keep separate keyboard modes for it.
fn leave_modes(out: &mut impl Write) -> io::Result<()> {
    execute!(
        out,
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableMouseCapture
    )
}

/// Ask the terminal to set the clipboard (OSC 52). Terminals do not confirm
/// it, and tmux passes it on only when its `set-clipboard` option allows that.
fn write_clipboard(out: &mut impl Write, text: &str) -> io::Result<()> {
    write!(out, "\x1b]52;c;{}\x07", BASE64_STANDARD.encode(text))?;
    out.flush()
}

/// Leave the terminal modes before the panic hook that is installed now runs.
fn leave_modes_on_panic() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = leave_modes(&mut io::stdout());
        hook(info);
    }));
}

/// `$HOME` as it is set, and with symbolic links resolved.
fn home_names() -> Vec<std::path::PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return Vec::new();
    };
    let resolved = home.canonicalize().ok();
    std::iter::once(home)
        .chain(resolved)
        .filter(|home| home.is_absolute() && home.parent().is_some())
        .collect()
}

/// Run the UI until the user quits. The terminal is restored on every exit
/// path, including errors.
///
/// # Errors
///
/// Returns an error when the terminal cannot be drawn or read.
pub fn run(
    app: &Arc<EhtApp>,
    workspace: String,
    startup: Startup,
    tx: &Sender<Frame>,
    rx: &Receiver<Frame>,
) -> Result<()> {
    let mut model = Model::new(workspace.clone(), app.visibility());
    model.home = home_names();
    // In the footer only until there is a Session whose transcript takes it.
    model.startup_line = app.take_import_line();
    model.notice.clone_from(&model.startup_line);
    if let Startup::Resume(id) = &startup {
        model.resumed = Some(id.clone());
    }
    let mut terminal = ratatui::init();
    leave_modes_on_panic();
    if let Err(error) = enter_modes(&mut io::stdout()) {
        tracing::warn!(%error, "could not set the terminal modes");
    }
    match startup {
        Startup::New | Startup::Continue => dispatch(
            app,
            tx,
            Action::CreateSession {
                provider: crate::types::AUTO_PROVIDER.to_string(),
                workspace,
            },
        ),
        Startup::Resume(id) => dispatch(app, tx, Action::ResumeSession(id)),
        Startup::ListAndExit => {}
    }
    let mut auth = AuthWorkers::new();
    let result = event_loop(&mut terminal, app, &mut model, &mut auth, tx, rx);
    let _ = leave_modes(&mut io::stdout());
    ratatui::restore();
    auth.shutdown();
    result
}

fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &Arc<EhtApp>,
    model: &mut Model,
    auth: &mut AuthWorkers,
    tx: &Sender<Frame>,
    rx: &Receiver<Frame>,
) -> Result<()> {
    let mut dirty = true;
    let mut last_wf_refresh = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or_else(std::time::Instant::now);
    let mut last_spinner_frame = Instant::now();
    let mut output = output::Output::new();
    while !model.quit {
        dirty |= drain_frames(app, model, &mut output, rx);
        while let Some(event) = auth.try_recv() {
            if let Some(action) = model.on_auth(event) {
                route(app, tx, auth, action);
            }
            dirty = true;
        }
        dirty |= model.files.arrived();
        dirty |= model.expire_quit(Instant::now());
        // Idle first: a child is in the ledger before its turn can end.
        let idle = model.loop_session().map(|id| app.is_idle(id));
        let revision = model.revision;
        let (generation, turn) = model.loop_ledger_key();
        let (spent, running) = app.loop_ledger().sync(generation, turn);
        model.loop_children(spent, running);
        dirty |= model.revision != revision;
        if let Some(idle) = idle {
            let revision = model.revision;
            let action = model.loop_tick(Instant::now(), idle);
            // Before the repetition goes out, so that what it causes counts.
            let (generation, turn) = model.loop_ledger_key();
            app.loop_ledger().sync(generation, turn);
            if let Some(action) = action {
                if let Some(id) = model.loop_input() {
                    app.expect_repetition(id);
                }
                route(app, tx, auth, action);
            }
            dirty |= model.revision != revision;
        }
        {
            let revision = model.revision;
            if let Some(action) = monitor_tick(app, model) {
                route(app, tx, auth, action);
            }
            dirty |= model.revision != revision;
        }
        // Workflow snapshots refresh on a slow tick while the panel is open
        // or a run is active; the clone is small next to a redraw.
        let wf_watching = model.watching_workflows();
        if wf_watching && last_wf_refresh.elapsed() > std::time::Duration::from_millis(500) {
            let revision = model.revision;
            model.set_workflow_runs(app.workflow_views());
            last_wf_refresh = Instant::now();
            dirty |= model.revision != revision;
        }
        let spinning = model.working().is_some();
        if dirty || (spinning && last_spinner_frame.elapsed() >= SPINNER_TICK) {
            terminal.draw(|frame| view::draw(frame, model))?;
            last_spinner_frame = Instant::now();
            dirty = false;
        }
        let poll = if spinning {
            TICK.min(SPINNER_TICK.saturating_sub(last_spinner_frame.elapsed()))
        } else {
            TICK
        };
        let mut wait = poll;
        for _ in 0..MAX_EVENTS_PER_FRAME {
            if model.quit || !event::poll(wait)? {
                break;
            }
            wait = Duration::ZERO;
            let (action, changed) = handle_event(model, event::read()?);
            output.sync_selection(app, model);
            match action {
                Some(Action::Mcp(McpAction::Login { workspace, name })) => {
                    login_to_mcp_server(terminal, app, model, &workspace, &name)?;
                    dirty = true;
                }
                Some(action) => route(app, tx, auth, action),
                None => {}
            }
            dirty |= changed;
            if let Some(text) = model.clipboard.take() {
                let label = model
                    .clipboard_label
                    .take()
                    .unwrap_or("the latest response");
                match write_clipboard(&mut io::stdout(), &text) {
                    Ok(()) => model.notice = Some(format!("Sent {label} to the clipboard")),
                    Err(error) => model.command_diagnostic(format!("could not copy: {error}")),
                }
                dirty = true;
            }
        }
    }
    Ok(())
}

/// Show what the monitors are at, and send a notification when the Session can
/// take one.
pub(crate) fn monitor_tick(app: &EhtApp, model: &mut Model) -> Option<Action> {
    model.set_monitors(app.monitor_views());
    let session_id = model.monitor_due()?;
    let notification = app.take_notification(&session_id)?;
    let action = model.send_notification(&notification)?;
    if let Action::Send { input_id, .. } = &action {
        app.expect_notification(input_id, &notification.monitor_id);
    }
    Some(action)
}

/// Fold one terminal event; returns the backend call it asks for and whether
/// the screen changed.
fn handle_event(model: &mut Model, event: Event) -> (Option<Action>, bool) {
    let changed = match event {
        Event::Key(key) => return model.handle_key(key),
        Event::Paste(text) => return (model.on_paste(&text), true),
        Event::Mouse(mouse) => {
            let scroll = model.scroll;
            match mouse.kind {
                MouseEventKind::ScrollUp => model.scroll_transcript(-WHEEL_ROWS),
                MouseEventKind::ScrollDown => model.scroll_transcript(WHEEL_ROWS),
                _ => {}
            }
            model.scroll != scroll
        }
        Event::Resize(..) => true,
        _ => false,
    };
    (None, changed)
}

fn drain_frames(
    app: &EhtApp,
    model: &mut Model,
    output: &mut output::Output,
    rx: &Receiver<Frame>,
) -> bool {
    let mut dirty = false;
    while let Ok((name, payload)) = rx.try_recv() {
        if name == "output.commit" {
            output.commit(model, payload);
            continue;
        }
        if !output.managed_questions() && name == "tool.question" {
            open_legacy_question(model, &payload);
        }
        dirty |= apply_frame(model, &name, &payload);
        output.sync_selection(app, model);
    }
    if let Some(notice) = output.tick(app, model) {
        model.notice = Some(notice.into());
        dirty = true;
    }
    dirty
}

fn open_legacy_question(model: &Model, payload: &Value) {
    let is_new = payload
        .get("requestId")
        .and_then(Value::as_str)
        .is_some_and(|id| !model.questions.iter().any(|q| q.request_id == id));
    if is_new && let Some(url) = payload.get("browserUrl").and_then(Value::as_str) {
        spawn_browser(url);
    }
}

fn apply_frame(model: &mut Model, name: &str, payload: &Value) -> bool {
    let revision = model.revision;
    match name {
        "tui.diagnostic" => {
            if let Some(text) = payload.as_str() {
                model.command_diagnostic(text.to_string());
                return true;
            }
        }
        "tui.notice" => {
            let notice = payload.as_str();
            if notice != model.notice.as_deref() {
                model.notice = notice.map(str::to_string);
                return true;
            }
        }
        "tui.workspace" => {
            if let Some(path) = payload["path"].as_str() {
                let notice = format!("Opened {path}");
                let line = payload["import"].as_str();
                if model.workspace != path
                    || model.notice.as_ref() != Some(&notice)
                    || line.is_some()
                {
                    model.workspace = path.to_string();
                    model.notice = Some(notice);
                    if let Some(line) = line {
                        model.announce(line);
                    }
                    return true;
                }
            }
        }
        "tui.select" => {
            if let Some(id) = payload.as_str() {
                model.select(id);
                if let Some(line) = model.startup_line.take() {
                    model.notice = None;
                    model.announce(&line);
                }
            }
        }
        _ => model.apply_event(name, payload),
    }
    revision != model.revision
}

/// Hand an action to the worker that runs it.
fn route(app: &Arc<EhtApp>, tx: &Sender<Frame>, auth: &mut AuthWorkers, action: Action) {
    match action {
        Action::Auth(action) => auth.run(action),
        action => dispatch(app, tx, action),
    }
}

/// Run one action on a worker thread; failures come back as a notice.
fn dispatch(app: &Arc<EhtApp>, tx: &Sender<Frame>, action: Action) {
    accept(app, &action);
    let app = Arc::clone(app);
    let tx = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("eht-tui-action".to_string())
        .spawn(move || {
            let frame = match execute(&app, action) {
                Ok(Some(frame)) => frame,
                Ok(None) => return,
                Err(error) => ("tui.diagnostic".to_string(), json!(format!("{error:#}"))),
            };
            let _ = tx.send(frame);
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "could not start a TUI action thread");
    }
}

/// The part of an action that must happen in the order of the key presses.
pub(crate) fn accept(app: &EhtApp, action: &Action) {
    match action {
        Action::Send {
            session_id,
            input_id,
            text,
        } => app.accept_input(session_id, input_id.clone(), text.clone()),
        // Monitors belong to the Session that is left.
        Action::CreateSession { .. } => app.stop_monitors("/new"),
        Action::OpenWorkspace(_) => app.stop_monitors("/open"),
        Action::MonitorStop(None) => app.stop_monitors("/monitor stop all"),
        Action::MonitorStop(Some(id)) => {
            app.stop_monitor(id);
        }
        _ => {}
    }
}

#[expect(clippy::too_many_lines, reason = "one arm per action")]
pub(crate) fn execute(app: &EhtApp, action: Action) -> Result<Option<Frame>> {
    let notice = |text: String| Some(("tui.notice".to_string(), json!(text)));
    Ok(match action {
        Action::OpenWorkspace(path) => {
            let path = app.open_workspace(&path)?;
            let line = app.take_import_line();
            Some((
                "tui.workspace".to_string(),
                json!({ "path": path, "import": line }),
            ))
        }
        Action::CreateSession {
            provider,
            workspace,
        } => {
            let session = app.create_session(&provider, &workspace)?;
            Some(("tui.select".to_string(), json!(session.id)))
        }
        Action::ResumeSession(id) => {
            app.resume_session(&id)?;
            Some(("tui.select".to_string(), json!(id)))
        }
        // `accept` has queued the text.
        Action::Send { session_id, .. } => {
            app.deliver_inputs(&session_id)?;
            None
        }
        Action::Interrupt(id) => {
            app.interrupt(&id)?;
            notice("Interrupted".to_string())
        }
        Action::ListModels {
            session_id,
            request,
        } => {
            // A failure is part of the reply: the list is waiting for it.
            let reply = match app.list_models(&session_id) {
                Ok((models, problem)) => {
                    json!({ "request": request, "models": models, "problem": problem })
                }
                Err(error) => json!({ "request": request, "error": format!("{error:#}") }),
            };
            Some(("tui.models".to_string(), reply))
        }
        Action::ListSkills {
            session_id,
            request,
            show,
        } => {
            // A failure is part of the reply: completion is waiting for it.
            let (skills, problem) = match app.list_skills(&session_id) {
                Ok(list) => (list.skills, list.problem),
                Err(error) => (Vec::new(), Some(format!("{error:#}"))),
            };
            let reply = json!({
                "sessionId": session_id,
                "request": request,
                "show": show,
                "skills": skills,
                "problem": problem,
            });
            Some(("tui.skills".to_string(), reply))
        }
        Action::SetPlanMode { session_id, active } => {
            app.set_plan_mode(&session_id, active)?;
            None
        }
        Action::SetModel { session_id, model } => {
            app.set_model(&session_id, &model)?;
            let name = crate::models::model_name(&model);
            notice(format!("Model {name} applies from the next turn"))
        }
        Action::SetEffort { session_id, effort } => {
            app.set_run_options(&session_id, false, Some(effort))?;
            notice(format!(
                "Effort {} applies from the next turn",
                effort.as_str()
            ))
        }
        Action::CycleMode(session_id) => {
            let mode = app.cycle_mode(&session_id)?;
            notice(format!("Mode set: {mode}"))
        }
        Action::CycleEffort(session_id) => {
            let effort = app.cycle_effort(&session_id)?;
            let effort = effort.map_or("default", ReasoningEffort::as_str);
            notice(format!("Effort {effort} applies from the next turn"))
        }
        Action::SetVisibility(category, mode) => {
            app.set_visibility(category, mode);
            None
        }
        Action::Answer { request_id, answer } => {
            app.answer_question(&request_id, &answer)?;
            None
        }
        Action::Browse(url) => {
            spawn_browser(&url);
            None
        }
        Action::LoopBudgets {
            session_id,
            request,
        } => {
            // A failure is part of the reply: the loop is waiting for it.
            let reply = match app.loop_budgets(&session_id) {
                Ok(budgets) => json!({ "request": request, "budgets": budgets }),
                Err(error) => json!({ "request": request, "error": format!("{error:#}") }),
            };
            Some(("tui.loop".to_string(), reply))
        }
        Action::Mcp(action) => execute_mcp(app, &mcp::Environment::current(), action),
        // `route` hands these to the login workers instead, and `accept`
        // stops monitors.
        Action::Auth(_) | Action::MonitorStop(_) => None,
        Action::SetMode { session_id, mode } => {
            app.set_mode(&session_id, &mode)?;
            Some(("tui.notice".to_string(), json!(format!("Mode set: {mode}"))))
        }
        Action::WorkflowPause(run_id) => {
            let status = app
                .workflow_toggle_pause(&run_id)
                .map_err(anyhow::Error::msg)?;
            notice(format!("Workflow {status}"))
        }
        Action::WorkflowStopRun(run_id) => {
            app.workflow_stop_run(&run_id).map_err(anyhow::Error::msg)?;
            notice("Workflow stopping".to_string())
        }
        Action::WorkflowStopAgent(run_id, seq) => {
            app.workflow_stop_agent(&run_id, seq)
                .map_err(anyhow::Error::msg)?;
            notice(format!("Agent {seq} stopping"))
        }
        Action::WorkflowRestartAgent(run_id, seq) => {
            app.workflow_restart_agent(&run_id, seq)
                .map_err(anyhow::Error::msg)?;
            notice(format!("Agent {seq} restarting"))
        }
        Action::WorkflowSave(run_id) => {
            let path = app.workflow_save(&run_id).map_err(anyhow::Error::msg)?;
            notice(format!("Saved {}", path.display()))
        }
    })
}

fn execute_mcp(app: &EhtApp, env: &mcp::Environment, action: McpAction) -> Option<Frame> {
    let output = |session_id: Option<String>, text: Result<String>| {
        let text = text.unwrap_or_else(|error| format!("{error:#}"));
        let payload = json!({ "sessionId": session_id, "text": text });
        Some(("tui.mcp.output".to_string(), payload))
    };
    match action {
        McpAction::Overview {
            session_id,
            workspace,
            request,
            print,
        } => {
            // A failure is part of the reply: the list is waiting for it.
            let reply = match app.mcp_overview(env, Path::new(&workspace), session_id.as_deref()) {
                Ok(overview) => json!({ "overview": overview }),
                Err(error) => json!({ "error": format!("{error:#}") }),
            };
            let mut reply = reply;
            reply["workspace"] = json!(workspace);
            reply["sessionId"] = json!(session_id);
            reply["request"] = json!(request);
            reply["print"] = json!(print);
            Some(("tui.mcp".to_string(), reply))
        }
        McpAction::Names { workspace } => {
            // Completion only: a failure shows when the command runs.
            let overview = app.mcp_overview(env, Path::new(&workspace), None).ok()?;
            let reply = json!({ "workspace": workspace, "overview": overview });
            Some(("tui.mcp".to_string(), reply))
        }
        McpAction::Test {
            session_id,
            workspace,
            name,
        } => output(session_id, app.mcp_test(env, Path::new(&workspace), &name)),
        McpAction::Logout {
            session_id,
            workspace,
            name,
        } => output(
            session_id,
            app.mcp_logout(env, Path::new(&workspace), &name),
        ),
        McpAction::Add {
            session_id,
            workspace,
            server,
        } => output(session_id, app.mcp_add(env, Path::new(&workspace), &server)),
        McpAction::Change {
            session_id,
            workspace,
            name,
            scope,
            change,
        } => output(
            session_id,
            app.mcp_change(env, Path::new(&workspace), &name, scope, change),
        ),
        // The event loop runs it: it needs the terminal.
        McpAction::Login { .. } => None,
    }
}

/// `/mcp login`: jcode runs the OAuth flow on the terminal itself, so the UI
/// steps aside until it is done. Turns go on; their events wait.
fn login_to_mcp_server(
    terminal: &mut DefaultTerminal,
    app: &EhtApp,
    model: &mut Model,
    workspace: &str,
    name: &str,
) -> Result<()> {
    let command = app.mcp_login_command(&mcp::Environment::current(), Path::new(workspace), name);
    let mut command = match command {
        Ok(command) => command,
        Err(error) => {
            model.command_diagnostic(format!("{error:#}"));
            return Ok(());
        }
    };
    let mut out = io::stdout();
    leave_modes(&mut out)?;
    execute!(out, LeaveAlternateScreen, Show)?;
    disable_raw_mode()?;
    writeln!(
        out,
        "EHT is paused while jcode signs in. Ctrl+C cancels the login.\n"
    )?;
    let status = run_interruptible(&mut command);
    write!(out, "\nPress Enter to return to EHT ")?;
    out.flush()?;
    let _ = io::stdin().lock().read_line(&mut String::new());
    enable_raw_mode()?;
    execute!(out, EnterAlternateScreen)?;
    if let Err(error) = enter_modes(&mut out) {
        tracing::warn!(%error, "could not set the terminal modes");
    }
    terminal.clear()?;
    match status {
        Ok(status) if status.success() => model.notice = Some("MCP login finished".to_string()),
        Ok(_) => model.command_diagnostic("MCP login did not finish".to_string()),
        Err(error) => model.command_diagnostic(format!("could not run jcode: {error}")),
    }
    Ok(())
}

/// Run `command` so that Ctrl+C on the terminal stops it and not EHT. A caught
/// signal, unlike an ignored one, is back to its default in the child.
#[cfg(unix)]
fn run_interruptible(command: &mut std::process::Command) -> io::Result<std::process::ExitStatus> {
    extern "C" fn keep_running(_: libc::c_int) {}
    let handler = keep_running as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler does nothing, and the old ones are put back.
    let previous = [libc::SIGINT, libc::SIGQUIT]
        .map(|signal| (signal, unsafe { libc::signal(signal, handler) }));
    let status = command.status();
    for (signal, handler) in previous {
        // SAFETY: `handler` is what `signal` returned for this signal.
        unsafe {
            libc::signal(signal, handler);
        }
    }
    status
}

#[cfg(not(unix))]
fn run_interruptible(command: &mut std::process::Command) -> io::Result<std::process::ExitStatus> {
    command.status()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const PANIC_CHILD: &str = "EHT_TEST_PANIC_CHILD";

    fn has_leave_modes(output: &[u8]) -> bool {
        let mut expected = Vec::new();
        leave_modes(&mut expected).unwrap();
        output
            .windows(expected.len())
            .any(|window| window == expected)
    }

    #[test]
    fn leaving_switches_off_every_mode_that_entering_switched_on() {
        let bytes = |modes: fn(&mut Vec<u8>) -> io::Result<()>| {
            let mut out = Vec::new();
            modes(&mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        let (enter, leave) = (bytes(enter_modes), bytes(leave_modes));
        let switched = |text: &str, end: char| {
            let mut modes: Vec<_> = text
                .split("\x1b[?")
                .filter_map(|part| part.split_once(end))
                .filter_map(|(mode, _)| mode.parse::<u16>().ok())
                .collect();
            modes.sort_unstable();
            modes
        };
        for mode in [1000, 2004] {
            assert!(switched(&enter, 'h').contains(&mode), "{mode}: {enter:?}");
        }
        assert_eq!(switched(&enter, 'h'), switched(&leave, 'l'));
        assert!(enter.contains("\x1b[>1u") && leave.contains("\x1b[<1u"));
    }

    #[test]
    fn the_startup_line_lands_in_the_transcript_of_the_selected_session() {
        let line = "Imported 2 sessions from the previous version";
        let mut model = Model::new("/w".into(), crate::types::VisibilitySettings::default());
        model.startup_line = Some(line.into());
        apply_frame(
            &mut model,
            "sessions",
            &json!({"sessions": [{
                "id": "s", "provider": "auto", "workspace": {"path": "/w"},
                "status": "idle", "nativeRef": "n", "createdAt": "2026-12-01T00:00:00.000Z",
                "fastMode": false, "capabilities": {
                    "supportsNativePlanMode": false, "supportsMidSessionModelSwitch": true,
                    "supportsPerToolDisable": true, "supportsCustomToolApi": true,
                    "supportsPermissionCallback": false, "nativeSessionStoreVerified": true
                }
            }]}),
        );
        for _ in 0..2 {
            apply_frame(&mut model, "tui.select", &json!("s"));
        }
        let entries: Vec<_> = model.transcript("n").iter().map(|e| &e.text).collect();
        assert_eq!(entries, [line]);
        assert_eq!(model.notice, None);
    }

    #[test]
    fn the_clipboard_sequence_carries_the_text_in_base64() {
        let mut out = Vec::new();
        write_clipboard(&mut out, "返答\nok").unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b]52;c;6L+U562UCm9r\x07"
        );
    }

    #[test]
    fn only_wheel_events_of_the_mouse_do_something() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent};

        let mut model = Model::new("/w".into(), crate::types::VisibilitySettings::default());
        model.transcript_tail.set(20);
        let mut send = |kind| {
            let event = MouseEvent {
                kind,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            };
            let (action, changed) = handle_event(&mut model, Event::Mouse(event));
            assert_eq!(action, None);
            (changed, model.scroll)
        };
        assert_eq!(send(MouseEventKind::Moved), (false, None));
        assert_eq!(send(MouseEventKind::Down(MouseButton::Left)), (false, None));
        assert_eq!(send(MouseEventKind::ScrollDown), (false, None));
        assert_eq!(send(MouseEventKind::ScrollUp), (true, Some(17)));
        assert_eq!(send(MouseEventKind::ScrollUp), (true, Some(14)));
        send(MouseEventKind::ScrollDown);
        assert_eq!(send(MouseEventKind::ScrollDown), (true, None));
    }

    /// A panic hook is process-wide, so the panic happens in a second process
    /// that runs only this test.
    #[test]
    fn a_panic_leaves_the_terminal_modes() {
        if std::env::var_os(PANIC_CHILD).is_some() {
            std::panic::set_hook(Box::new(|_| {
                let _ = io::stdout().write_all(b"previous hook");
            }));
            leave_modes_on_panic();
            panic!("on purpose");
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tui::tests::a_panic_leaves_the_terminal_modes",
                "--nocapture",
            ])
            .env(PANIC_CHILD, "1")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            has_leave_modes(&output.stdout),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("previous hook"),
            "ratatui's own restore hook must still run"
        );
    }
}
