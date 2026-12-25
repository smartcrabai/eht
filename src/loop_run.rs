//! `/loop`: repeat one instruction at a fixed interval in the current Session
//! (ADR-0031, `tests/formal/loop.qnt`).
//!
//! [`LoopState`] is the state machine and knows no terminal and no jcode; the
//! `impl Model` block below connects it to the UI. A repetition goes out
//! exactly like typed input, so a leading `/skillname` is a skill call
//! (ADR-0030). Nothing here is written to disk, and no model tool reaches it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::LoopConfig;
use crate::event::{TokenUsage, ToolState};
use crate::tui::model::{Action, EntryKind, Model};
use crate::types::SessionStatus;

const DEFAULT_MAX_RUNS: u32 = 20;
const DEFAULT_MAX_MINUTES: u64 = 120;
const DEFAULT_MAX_TOKENS: u64 = 2_000_000;
/// The longest interval: one year. Longer ones are typing mistakes.
const MAX_INTERVAL_MINUTES: u64 = 366 * 24 * 60;

/// How to type the command.
pub(crate) const USAGE: &str = "Usage: /loop <Nm|Nh> <instruction> · /loop status · /loop stop";

/// The limits of one loop. Reaching any of them ends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Budgets {
    pub max_runs: u32,
    pub max_minutes: u64,
    /// Input plus output tokens of the loop's turns.
    pub max_tokens: u64,
}

impl From<&LoopConfig> for Budgets {
    fn from(config: &LoopConfig) -> Self {
        Self {
            max_runs: config.max_runs.unwrap_or(DEFAULT_MAX_RUNS),
            max_minutes: config.max_minutes.unwrap_or(DEFAULT_MAX_MINUTES),
            max_tokens: config.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        }
    }
}

/// What follows `/loop`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Start {
        interval: Duration,
        instruction: String,
    },
    Status,
    Stop,
}

/// Read the arguments of `/loop`. The instruction keeps its spaces and lines.
///
/// # Errors
///
/// Returns the text to show for a command that cannot be read.
pub(crate) fn parse(arguments: &str) -> Result<Command, String> {
    let arguments = arguments.trim();
    match arguments {
        "status" => return Ok(Command::Status),
        "stop" => return Ok(Command::Stop),
        _ => {}
    }
    let (every, instruction) = arguments
        .split_once(char::is_whitespace)
        .ok_or_else(|| USAGE.to_string())?;
    let minutes = minutes(every)
        .ok_or_else(|| format!("Bad interval {every}: use 1m or more, such as 5m or 2h"))?;
    Ok(Command::Start {
        interval: Duration::from_secs(minutes * 60),
        instruction: instruction.trim().to_string(),
    })
}

/// The minutes of `<N>m` or `<N>h`, at least one.
fn minutes(every: &str) -> Option<u64> {
    let (number, unit) = match every.strip_suffix('m') {
        Some(number) => (number, 1),
        None => (every.strip_suffix('h')?, 60),
    };
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let minutes = number.parse::<u64>().ok()?.checked_mul(unit)?;
    (1..=MAX_INTERVAL_MINUTES)
        .contains(&minutes)
        .then_some(minutes)
}

/// The running loop.
#[derive(Debug)]
pub(crate) struct Loop {
    pub(crate) session_id: String,
    instruction: String,
    interval: Duration,
    pub(crate) budgets: Budgets,
    started: Instant,
    /// The next time the interval is up.
    next: Instant,
    next_wall: DateTime<Local>,
    /// Since when a repetition waits to go out. However often the interval is
    /// up meanwhile, it stays one.
    due: Option<DateTime<Local>>,
    pub(crate) runs: u32,
    pub(crate) spent: u64,
    /// The part of `spent` that the [`Ledger`] counted.
    from_children: u64,
}

impl Loop {
    pub(crate) fn is_due(&self) -> bool {
        self.due.is_some()
    }

    /// `loop n/20 · next HH:MM · tokens/budget`
    pub(crate) fn status(&self) -> String {
        format!(
            "loop {}/{} · next {} · {}/{}",
            self.runs,
            self.budgets.max_runs,
            self.due.unwrap_or(self.next_wall).format("%H:%M"),
            tokens(self.spent),
            tokens(self.budgets.max_tokens),
        )
    }

    /// Note that the interval is up; true when that changes what is shown.
    fn tick(&mut self, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        self.due.get_or_insert(self.next_wall);
        // Skip every time that passed, on the grid of the first one.
        let step = self.interval.as_nanos();
        let steps = u32::try_from((now - self.next).as_nanos() / step + 1).unwrap_or(u32::MAX);
        let ahead = self.interval.saturating_mul(steps);
        self.next += ahead;
        self.next_wall += ahead;
        true
    }

    /// Why the loop must end, once no turn of it is under way.
    fn used_up(&self) -> Option<String> {
        if self.runs >= self.budgets.max_runs {
            Some(format!("reached the {}-run cap", self.budgets.max_runs))
        } else if self.spent >= self.budgets.max_tokens {
            Some(format!(
                "used up the budget of {} tokens",
                tokens(self.budgets.max_tokens)
            ))
        } else {
            None
        }
    }

    fn timed_out(&self, now: Instant) -> Option<String> {
        let minutes = self.budgets.max_minutes;
        (now.saturating_duration_since(self.started).as_secs() / 60 >= minutes)
            .then(|| format!("ran for the limit of {}", span(minutes)))
    }
}

/// `jcode` sends the usage of one model call several times as it grows.
#[derive(Debug, Default)]
pub(crate) struct Meter {
    /// The call being counted: its prompt counts and its output so far.
    call: Option<([u64; 3], u64)>,
}

impl Meter {
    /// The tokens that `usage` adds. `separate_cache`: the Provider reports
    /// cached prompt tokens beside `input`, not inside it.
    pub(crate) fn add(&mut self, usage: &TokenUsage, separate_cache: bool) -> u64 {
        let cached =
            [usage.cache_read_input, usage.cache_creation_input].map(Option::unwrap_or_default);
        let prompt = [usage.input, cached[0], cached[1]];
        let seen = self
            .call
            .filter(|(of, output)| *of == prompt && usage.output >= *output);
        self.call = Some((prompt, usage.output));
        if let Some((_, output)) = seen {
            return usage.output - output;
        }
        let total = usage.input.saturating_add(usage.output);
        if separate_cache {
            total.saturating_add(cached[0]).saturating_add(cached[1])
        } else {
            total
        }
    }

    /// The call is over: the next report belongs to another one.
    pub(crate) fn next_call(&mut self) {
        self.call = None;
    }
}

/// Whether `provider` reports cached prompt tokens beside `input`, not inside
/// it.
pub(crate) fn separate_cache(provider: &str) -> bool {
    matches!(
        provider.to_ascii_lowercase().as_str(),
        "anthropic" | "anthropic api" | "anthropic-api" | "claude"
    )
}

/// What the loop's turns cause outside their own Session: `eht_subagent`,
/// workflow runs and their agents, the advisor and model routing. The app
/// writes it, the UI reads it.
#[derive(Debug, Default)]
pub struct Ledger(Mutex<Books>);

#[derive(Debug, Default)]
struct Books {
    /// Which loop is counted; another one starts from nothing.
    generation: u64,
    /// The Session in which a repetition is under way.
    turn: Option<String>,
    works: HashMap<String, Counted>,
    spent: u64,
}

#[derive(Debug)]
struct Counted {
    /// Fixed when the work first begins, so that a resumed workflow keeps it.
    of_loop: bool,
    running: u32,
}

impl Ledger {
    fn books(&self) -> MutexGuard<'_, Books> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Say which loop runs and where its repetition is under way. Returns the
    /// tokens counted for that loop and whether any of its work still runs.
    pub(crate) fn sync(&self, generation: u64, turn: Option<&str>) -> (u64, bool) {
        let mut books = self.books();
        if books.generation != generation {
            *books = Books {
                generation,
                ..Books::default()
            };
        }
        books.turn = turn.map(str::to_string);
        let running = books.works.values().any(|w| w.of_loop && w.running > 0);
        (books.spent, running)
    }

    /// Note that `work` of `session_id` runs until the returned value drops.
    /// `typed_turn` says that a turn which is not a repetition is under way
    /// there, and so caused it.
    pub(crate) fn begin(self: &Arc<Self>, session_id: &str, work: &str, typed_turn: bool) -> Work {
        let mut books = self.books();
        let of_loop = !typed_turn && books.turn.as_deref() == Some(session_id);
        let counted = books.works.entry(work.to_string()).or_insert(Counted {
            of_loop,
            running: 0,
        });
        counted.running += 1;
        let of_loop = counted.of_loop;
        Work {
            of_loop,
            generation: books.generation,
            id: work.to_string(),
            ledger: Arc::clone(self),
        }
    }
}

/// One piece of work under way.
#[derive(Debug)]
pub(crate) struct Work {
    ledger: Arc<Ledger>,
    of_loop: bool,
    generation: u64,
    id: String,
}

impl Work {
    /// Whether a repetition caused it.
    pub(crate) fn of_loop(&self) -> bool {
        self.of_loop
    }

    /// Count tokens the work used.
    pub(crate) fn add(&self, tokens: u64) {
        let mut books = self.ledger.books();
        if books.generation == self.generation
            && books.works.get(&self.id).is_some_and(|w| w.of_loop)
        {
            books.spent = books.spent.saturating_add(tokens);
        }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let mut books = self.ledger.books();
        if books.generation == self.generation
            && let Some(work) = books.works.get_mut(&self.id)
        {
            work.running = work.running.saturating_sub(1);
        }
    }
}

/// A repetition from the moment it goes out until its Session is idle again.
/// It outlives a `/loop stop`, which interrupts nothing.
#[derive(Debug)]
struct Turn {
    session_id: String,
    input_id: String,
    failed: bool,
    meter: Meter,
}

/// What is left to say about a loop that ended.
#[derive(Debug)]
pub(crate) struct Ended {
    session_id: String,
    reason: String,
    pub(crate) runs: u32,
    pub(crate) spent: u64,
    from_children: u64,
    max_tokens: u64,
}

/// The one loop of this process.
#[derive(Debug, Default)]
pub struct LoopState {
    pub(crate) active: Option<Loop>,
    /// The last loop that ended, until another one starts.
    pub(crate) ended: Option<Ended>,
    turn: Option<Turn>,
    /// A `/loop` that waits for its budgets: request, Session, interval and
    /// instruction.
    starting: Option<(u64, String, Duration, String)>,
    requests: u64,
    /// The input of the latest repetition, which never goes to the composer.
    input_id: Option<String>,
    /// Counts the loops that started.
    generation: u64,
    /// Whether work that the loop's turns caused still runs.
    children_running: bool,
}

impl LoopState {
    /// Whether a repetition is under way.
    pub(crate) fn turn_running(&self) -> bool {
        self.turn.is_some()
    }
}

impl Model {
    /// The Session whose idleness [`Model::loop_tick`] wants to know.
    pub(crate) fn loop_session(&self) -> Option<&str> {
        let turn = self.looping.turn.as_ref().map(|turn| &turn.session_id);
        let active = self
            .looping
            .active
            .as_ref()
            .map(|active| &active.session_id);
        turn.or(active).map(String::as_str)
    }

    /// The input of the latest repetition.
    pub(crate) fn loop_input(&self) -> Option<&str> {
        self.looping.input_id.as_deref()
    }

    /// What [`Ledger::sync`] wants to know.
    pub(crate) fn loop_ledger_key(&self) -> (u64, Option<&str>) {
        let turn = self.looping.turn.as_ref().map(|turn| &turn.session_id);
        (self.looping.generation, turn.map(String::as_str))
    }

    /// The reply of [`Ledger::sync`].
    pub(crate) fn loop_children(&mut self, spent: u64, running: bool) {
        self.looping.children_running = running;
        let counted = match (&mut self.looping.active, &mut self.looping.ended) {
            (Some(active), _) => Some((&mut active.spent, &mut active.from_children)),
            (None, Some(ended)) => Some((&mut ended.spent, &mut ended.from_children)),
            (None, None) => None,
        };
        if let Some((total, seen)) = counted
            && spent > *seen
        {
            *total = total.saturating_add(spent - *seen);
            *seen = spent;
            self.revision += 1;
        }
    }

    /// Why `/loop` cannot start in `session_id` now.
    fn loop_refusal(&self, session_id: &str) -> Option<&'static str> {
        let session = self.sessions.iter().find(|s| s.id == session_id)?;
        if session.mode.as_deref() == Some("plangoal") {
            Some("/loop does not run in PlanGoal mode: /mode interactive first")
        } else if self.in_skill_run(&session.native_ref) {
            Some("/loop does not start during a skill run: wait for done/blocked or interrupt it")
        } else {
            None
        }
    }

    /// The status line of the loop, while one runs.
    pub(crate) fn loop_status(&self) -> Option<String> {
        self.looping.active.as_ref().map(Loop::status)
    }

    /// Run `/loop`; `arguments` is what follows the word.
    pub(crate) fn loop_command(&mut self, arguments: &str) -> Option<Action> {
        match parse(arguments) {
            Ok(Command::Start {
                interval,
                instruction,
            }) => self.start_loop(interval, instruction),
            Ok(Command::Status) => {
                let text = self.describe_loop();
                self.loop_card(&text);
                None
            }
            Ok(Command::Stop) => {
                if !self.stop_loop("/loop stop") {
                    self.notice = Some("No loop is running".to_string());
                }
                None
            }
            Err(problem) => {
                self.notice = Some(problem);
                None
            }
        }
    }

    fn start_loop(&mut self, interval: Duration, instruction: String) -> Option<Action> {
        if self.looping.active.is_some() || self.looping.starting.is_some() {
            self.notice = Some("A loop is already running: /loop stop first".to_string());
            return None;
        }
        if instruction.starts_with('/') {
            let name = crate::skills::invocation(&instruction).map(|(name, _)| name.to_string());
            match name {
                Some(name) if self.may_be_skill(&name) && !Self::is_command(&name) => {}
                Some(name) => {
                    self.notice = Some(format!("/{name} is not a skill, so it cannot be looped"));
                    return None;
                }
                None => {
                    self.notice = Some("Unknown command in the instruction · /help".to_string());
                    return None;
                }
            }
        }
        let Some(session_id) = self.current().map(|session| session.id.clone()) else {
            self.notice = Some("No Session selected".to_string());
            return None;
        };
        if let Some(refusal) = self.loop_refusal(&session_id) {
            self.notice = Some(refusal.to_string());
            return None;
        }
        self.looping.requests += 1;
        let request = self.looping.requests;
        self.looping.starting = Some((request, session_id.clone(), interval, instruction));
        Some(Action::LoopBudgets {
            session_id,
            request,
        })
    }

    /// The reply to [`Action::LoopBudgets`]: the loop starts, and its first
    /// repetition is due at once.
    pub(crate) fn receive_loop_budgets(&mut self, payload: &Value) {
        let request = payload["request"].as_u64();
        let Some((_, session_id, interval, instruction)) = self
            .looping
            .starting
            .take_if(|(expected, ..)| Some(*expected) == request)
        else {
            return;
        };
        let Ok(budgets) = Budgets::deserialize(&payload["budgets"]) else {
            let problem = payload["error"].as_str().unwrap_or("no budgets");
            self.command_diagnostic(format!("The loop did not start: {problem}"));
            return;
        };
        if budgets.max_runs == 0 || budgets.max_minutes == 0 || budgets.max_tokens == 0 {
            self.command_diagnostic(
                "The loop did not start: every loop budget in config.yaml must be at least 1"
                    .to_string(),
            );
            return;
        }
        if let Some(refusal) = self.loop_refusal(&session_id) {
            self.command_diagnostic(refusal.to_string());
            return;
        }
        let now = Instant::now();
        let wall = Local::now();
        self.looping.generation += 1;
        self.looping.children_running = false;
        self.looping.ended = None;
        self.looping.active = Some(Loop {
            session_id,
            instruction,
            interval,
            budgets,
            started: now,
            next: now + interval,
            next_wall: wall + interval,
            due: Some(wall),
            runs: 0,
            spent: 0,
            from_children: 0,
        });
        self.revision += 1;
    }

    /// Advance the loop: settle a repetition that is over, note a due one, and
    /// send it when its Session is idle. `idle` is whether the app has nothing
    /// under way in [`Model::loop_session`].
    pub(crate) fn loop_tick(&mut self, now: Instant, idle: bool) -> Option<Action> {
        if self.quit {
            self.abandon_loop("eht is quitting");
            return None;
        }
        self.settle_loop_turn(idle);
        let active = self.looping.active.as_mut()?;
        if active.tick(now) {
            self.revision += 1;
        }
        let session_id = active.session_id.clone();
        let due = active.is_due();
        // Children that go on between repetitions can use up the budget too.
        let used_up = self.looping.turn.is_none().then(|| active.used_up());
        if let Some(reason) = used_up.flatten().or_else(|| active.timed_out(now)) {
            self.stop_loop(&reason);
            return None;
        }
        if self
            .current()
            .is_none_or(|session| session.id != session_id)
        {
            self.stop_loop("the session changed");
            return None;
        }
        if !due
            || !idle
            || self.looping.turn.is_some()
            || self.looping.children_running
            || !self.is_free(&session_id)
        {
            return None;
        }
        let active = self.looping.active.as_mut()?;
        active.due = None;
        active.runs += 1;
        let instruction = active.instruction.clone();
        // A repetition must not move a transcript the user is reading.
        let scroll = self.scroll;
        let action = self.send_input(&instruction);
        self.scroll = scroll;
        if let Some(Action::Send { input_id, .. }) = &action {
            self.looping.input_id = Some(input_id.clone());
            self.looping.turn = Some(Turn {
                session_id,
                input_id: input_id.clone(),
                failed: false,
                meter: Meter::default(),
            });
        }
        action
    }

    /// No turn, question, waiting input, `PlanGoal` mode or skill run, as far as
    /// the UI knows.
    pub(crate) fn is_free(&self, session_id: &str) -> bool {
        let Some(session) = self.sessions.iter().find(|s| s.id == session_id) else {
            return false;
        };
        !session.is_busy()
            && self.pending().next().is_none()
            && self.loop_refusal(session_id).is_none()
    }

    /// End the repetition under way once its Session is idle again, and the
    /// loop with it when it failed or used up a budget.
    pub(crate) fn settle_loop_turn(&mut self, idle: bool) {
        let Some(turn) = &self.looping.turn else {
            return;
        };
        let session = self.sessions.iter().find(|s| s.id == turn.session_id);
        if !idle
            || session.is_some_and(crate::app::SessionView::is_busy)
            || self.has_pending_input(&turn.input_id)
        {
            return;
        }
        let failed = turn.failed || session.is_none_or(|s| s.status == SessionStatus::Error);
        self.looping.turn = None;
        self.revision += 1;
        if failed {
            self.stop_loop("its turn failed");
        } else if let Some(reason) = self.looping.active.as_ref().and_then(Loop::used_up) {
            self.stop_loop(&reason);
        }
    }

    /// End the loop and say why. False when there was none.
    pub(crate) fn stop_loop(&mut self, reason: &str) -> bool {
        let starting = self.looping.starting.take().is_some();
        let Some(active) = self.looping.active.take() else {
            return starting;
        };
        let mut text = format!(
            "Loop stopped: {reason} · {}/{} runs · {}/{} tokens",
            active.runs,
            active.budgets.max_runs,
            tokens(active.spent),
            tokens(active.budgets.max_tokens),
        );
        if self.looping.children_running {
            text.push_str("\nChild sessions that still run are not stopped.");
        }
        let native_ref = self
            .sessions
            .iter()
            .find(|session| session.id == active.session_id)
            .map(|session| session.native_ref.clone());
        if let Some(native_ref) = native_ref {
            self.push(&native_ref, EntryKind::Card, &text);
        }
        self.looping.ended = Some(Ended {
            session_id: active.session_id,
            reason: reason.to_string(),
            runs: active.runs,
            spent: active.spent,
            from_children: active.from_children,
            max_tokens: active.budgets.max_tokens,
        });
        self.revision += 1;
        true
    }

    /// `/new` and `/open` leave the Session: the loop and what it still runs
    /// are no longer this UI's business.
    pub(crate) fn abandon_loop(&mut self, reason: &str) {
        self.stop_loop(reason);
        self.looping.turn = None;
    }

    /// Esc or Ctrl+C interrupts `session_id`. A repetition that is interrupted
    /// ends the loop.
    pub(crate) fn loop_interrupted(&mut self, session_id: &str) {
        if self
            .looping
            .turn
            .take_if(|turn| turn.session_id == session_id)
            .is_some()
        {
            self.stop_loop("interrupted");
        }
    }

    /// Take the repetition out of `ids` that came back unsent: it has not run,
    /// and it is not the user's draft.
    pub(crate) fn loop_input_returned(&mut self, id: &str) -> bool {
        if self.looping.input_id.as_deref() != Some(id) {
            return false;
        }
        if let Some(turn) = self
            .looping
            .turn
            .as_mut()
            .filter(|turn| turn.input_id == id)
        {
            turn.failed = true;
        }
        true
    }

    /// What a stream event says about the repetition under way: a failure, or
    /// tokens. Only the Session's own events arrive here; child sessions are
    /// counted through the [`Ledger`].
    pub(crate) fn loop_stream(&mut self, session_ref: &str, payload: &Value) {
        // Until the repetition is sent, what the Session reports belongs to
        // the turn before it.
        if let Some(turn) = &self.looping.turn
            && self.has_pending_input(&turn.input_id)
        {
            return;
        }
        let separate = self.separate_cache(session_ref);
        let Some(turn) = self.looping.turn.as_mut() else {
            return;
        };
        let session = self.sessions.iter().find(|s| s.id == turn.session_id);
        if session.is_none_or(|session| session.native_ref != session_ref) {
            return;
        }
        if payload["error"] == true {
            turn.failed = true;
        }
        if payload["tool"]["state"]
            .as_str()
            .is_some_and(|state| state != tool_state(ToolState::Running))
        {
            turn.meter.next_call();
        }
        if let Ok(usage) = TokenUsage::deserialize(&payload["usage"]) {
            let added = turn.meter.add(&usage, separate);
            // After `/loop stop` the turn goes on; its tokens are still the
            // loop's.
            let spent = match (&mut self.looping.active, &mut self.looping.ended) {
                (Some(active), _) if active.session_id == turn.session_id => &mut active.spent,
                (None, Some(ended)) if ended.session_id == turn.session_id => &mut ended.spent,
                _ => return,
            };
            if added > 0 {
                *spent = spent.saturating_add(added);
                self.revision += 1;
            }
        }
    }

    fn describe_loop(&self) -> String {
        let Some(active) = &self.looping.active else {
            return match &self.looping.ended {
                Some(ended) => format!(
                    "No loop is running\nThe last one stopped: {} · {} runs · {}/{} tokens",
                    ended.reason,
                    ended.runs,
                    tokens(ended.spent),
                    tokens(ended.max_tokens),
                ),
                None => "No loop is running".to_string(),
            };
        };
        let elapsed = active.started.elapsed().as_secs() / 60;
        let waiting = if self.looping.children_running && !self.looping.turn_running() {
            " · the next repetition waits for child sessions"
        } else if active.is_due() && !self.looping.turn_running() {
            " · a repetition waits for the session to be idle"
        } else {
            ""
        };
        format!(
            "Loop every {}: {}\n{}{waiting}\nRuns {}/{} · tokens {}/{} · time {}/{}",
            span(active.interval.as_secs() / 60),
            active.instruction,
            active.status(),
            active.runs,
            active.budgets.max_runs,
            tokens(active.spent),
            tokens(active.budgets.max_tokens),
            span(elapsed),
            span(active.budgets.max_minutes),
        )
    }

    fn loop_card(&mut self, text: &str) {
        let session_ref = self
            .current()
            .map_or_else(String::new, |session| session.native_ref.clone());
        self.push(&session_ref, EntryKind::Card, text);
        self.scroll = None;
    }
}

/// How a [`ToolState`] reads in an event.
fn tool_state(state: ToolState) -> &'static str {
    match state {
        ToolState::Running => "running",
        ToolState::Done => "done",
        ToolState::Failed => "failed",
    }
}

/// `950`, `12.3k`, `2M`; rounded down, so that a budget never looks used up
/// before it is.
fn tokens(count: u64) -> String {
    let (unit, suffix) = match count {
        0..1_000 => return count.to_string(),
        1_000..1_000_000 => (1_000, "k"),
        _ => (1_000_000, "M"),
    };
    match count % unit * 10 / unit {
        0 => format!("{}{suffix}", count / unit),
        tenth => format!("{}.{tenth}{suffix}", count / unit),
    }
}

/// `5m`, `2h`, `1h30m`.
fn span(minutes: u64) -> String {
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h{minutes}m"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn usage(input: u64, output: u64, cache_read: Option<u64>) -> TokenUsage {
        TokenUsage {
            input,
            output,
            cache_read_input: cache_read,
            cache_creation_input: None,
            effective_budget: None,
        }
    }

    #[test]
    fn the_command_takes_minutes_or_hours_from_one_minute() {
        let start = |arguments| match parse(arguments) {
            Ok(Command::Start {
                interval,
                instruction,
            }) => Some((interval.as_secs(), instruction)),
            _ => None,
        };
        assert_eq!(start("1m check"), Some((60, "check".into())));
        assert_eq!(start("90m a  b\nc "), Some((5400, "a  b\nc".into())));
        assert_eq!(start("2h /review src"), Some((7200, "/review src".into())));
        assert_eq!(parse(" status "), Ok(Command::Status));
        assert_eq!(parse("stop"), Ok(Command::Stop));
        for bad in [
            "",
            "5m",
            "0m x",
            "0h x",
            "30s x",
            "5 x",
            "m x",
            "+5m x",
            "1.5h x",
            "99999999999999999999h x",
            "100000000h x",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_snapshots_of_one_call_count_once() {
        let mut meter = Meter::default();
        assert_eq!(meter.add(&usage(100, 1, None), false), 101);
        assert_eq!(meter.add(&usage(100, 40, None), false), 39);
        assert_eq!(meter.add(&usage(100, 40, None), false), 0);
        // A larger prompt is another call.
        assert_eq!(meter.add(&usage(150, 10, None), false), 160);
        // So is the same prompt after a tool ran.
        meter.next_call();
        assert_eq!(meter.add(&usage(150, 10, None), false), 160);
    }

    #[test]
    fn cached_tokens_count_once_whether_the_provider_reports_them_apart_or_not() {
        let report = usage(100, 10, Some(900));
        assert_eq!(Meter::default().add(&report, true), 1010);
        assert_eq!(Meter::default().add(&report, false), 110);
    }

    #[test]
    fn counts_and_spans_are_short() {
        for (count, shown) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1k"),
            (12_345, "12.3k"),
            (999_999, "999.9k"),
            (2_000_000, "2M"),
        ] {
            assert_eq!(tokens(count), shown);
        }
        assert_eq!(
            (span(5), span(120), span(90)),
            ("5m".into(), "2h".into(), "1h30m".into())
        );
    }
}
