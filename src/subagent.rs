//! EHT-owned subagents (PR8, ADR-0021): child SDK sessions with a dedicated
//! model, spawned through the `eht_subagent` tool. No swarm — the child is a
//! plain session in the user's shared runtime with no custom tools, so it
//! cannot nest. A global cap bounds concurrent children; cancelling the
//! parent turn cancels the child.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use jcode_sdk::{ApiEvent, EventStream, JcodeClient};

use crate::event::{StreamChunk, TokenUsage, TurnAccumulator};
use crate::loop_run::{Meter, Work};
use crate::types::{ReasoningEffort, VisibilityCategory};

/// Longest a child may run before it is cancelled as a backstop; the parent
/// turn's own cancellation is the primary control.
const SUBAGENT_TIMEOUT: Duration = Duration::from_mins(30);
/// Poll cadence for events, cancellation, and slot waits.
const POLL: Duration = Duration::from_millis(100);
/// How long the last events of a cancelled child may take to arrive.
const LAST_USAGE: Duration = Duration::from_secs(2);

/// How an error starts when a child could not continue after it did something.
pub(crate) const PARTIAL_PROGRESS: &str = "the child got part of the way and could not continue";

/// Model fallback for one child session (ADR-0027). The rules are the app's;
/// this drives them.
pub(crate) trait ChildFallback {
    /// Put the first model and effort on the child. `false`: there is nothing to
    /// fall back from, so the child runs as without.
    fn start(&mut self, child_ref: &str) -> Result<bool, String>;
    /// The child showed text, ran a tool or finished.
    fn answering(&mut self);
    /// The model the child is on, when it is not its own.
    fn switched_to(&self) -> Option<&str>;
    /// After `failure`: `true` once the next attempt is on its way, `false` when
    /// `stopped`, an error when nothing more can be tried. `progress` says
    /// whether the child did something and whether it has the task.
    fn recover(
        &mut self,
        child_ref: &str,
        events: &EventStream,
        failure: &str,
        progress: (bool, bool),
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, String>;
}

/// Counting semaphore for the global concurrency cap.
pub struct SubagentSlots {
    state: Mutex<usize>,
    ready: Condvar,
}

impl SubagentSlots {
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new(cap),
            ready: Condvar::new(),
        }
    }

    /// Blocks until a slot is free or `cancelled` fires.
    fn acquire(&self, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        loop {
            {
                let mut count = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *count > 0 {
                    *count -= 1;
                    return Ok(());
                }
            }
            if cancelled() {
                return Err("cancelled while waiting for a subagent slot".to_string());
            }
            std::thread::sleep(POLL);
        }
    }

    fn release(&self) {
        let mut count = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count += 1;
        drop(count);
        self.ready.notify_one();
    }
}

/// What the child produced.
pub struct SubagentOutcome {
    /// Accumulated assistant text of the child's turn.
    pub text: String,
    /// True when the parent turn's cancellation stopped the child early.
    pub cancelled: bool,
    /// The first failure the runtime reported, or the timeout. It can hold
    /// provider text, so it is not for showing as it is.
    pub failure: Option<String>,
}

/// Runs one child session to completion. `parent_cancelled` polls the parent
/// turn's cancellation; when it fires the child is cancelled through the SDK
/// and the outcome reports the interruption.
///
/// # Errors
///
/// Returns an error for SDK failures and the slot wait; a cancelled or
/// timed-out child is an outcome, not an error.
#[expect(clippy::too_many_arguments, reason = "the parts of one child run")]
pub(crate) fn run_subagent(
    client: &JcodeClient,
    working_dir: Option<String>,
    model: Option<&str>,
    effort: Option<ReasoningEffort>,
    fallback: Option<&mut dyn ChildFallback>,
    task: &str,
    slots: &SubagentSlots,
    gate: &dyn Fn() -> Result<(), String>,
    parent_cancelled: &dyn Fn() -> bool,
    work: &Work,
) -> Result<SubagentOutcome, String> {
    slots.acquire(parent_cancelled)?;
    let _guard = SlotGuard(slots);
    run_child_session(
        client,
        working_dir,
        model,
        effort,
        fallback,
        task,
        false,
        gate,
        SUBAGENT_TIMEOUT,
        parent_cancelled,
        &|_| {},
        work,
    )
}

/// The tokens one child uses, read from a stream of its own so that nothing
/// which drains the driver's stream takes them away.
struct Usage<'a> {
    client: &'a JcodeClient,
    child_ref: &'a str,
    events: EventStream,
    meter: Meter,
    separate_cache: Option<bool>,
    /// The latest attempt has ended.
    done: bool,
    work: &'a Work,
}

impl Usage<'_> {
    fn read(&mut self, event: &ApiEvent) {
        self.done = matches!(event, ApiEvent::TurnDone { .. });
        match *event {
            ApiEvent::TokenUsage {
                input,
                output,
                cache_read_input,
                cache_creation_input,
                effective_budget,
                ..
            } => {
                let separate = *self.separate_cache.get_or_insert_with(|| {
                    self.client
                        .get_runtime_info(self.child_ref)
                        .ok()
                        .and_then(|runtime| runtime.provider)
                        .is_some_and(|provider| crate::loop_run::separate_cache(&provider))
                });
                let usage = TokenUsage {
                    input,
                    output,
                    cache_read_input,
                    cache_creation_input,
                    effective_budget,
                };
                self.work.add(self.meter.add(&usage, separate));
            }
            ApiEvent::ToolDone { .. } => self.meter.next_call(),
            // The next attempt may be on another model.
            ApiEvent::TurnDone { .. } => {
                self.meter.next_call();
                self.separate_cache = None;
            }
            _ => {}
        }
    }

    /// Read what has arrived.
    fn poll(&mut self) {
        while let Some(event) = self.events.next_timeout(Duration::ZERO) {
            self.read(&event);
        }
    }

    /// Read to the end of the last attempt.
    fn finish(&mut self) {
        self.poll();
        let deadline = Instant::now() + LAST_USAGE;
        while !self.done && Instant::now() < deadline && !self.client.is_closed() {
            if let Some(event) = self.events.next_timeout(POLL) {
                self.read(&event);
            }
        }
    }
}

/// The slot returns even when the child driver panics.
struct SlotGuard<'a>(&'a SubagentSlots);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// One child session driven to completion: created, optionally read-only and
/// model-overridden, fed one prompt, archived afterwards. Shared by
/// `eht_subagent` and the advisor (PR9).
///
/// # Errors
///
/// Returns an error for SDK failures; cancellation is an outcome.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_child_session(
    client: &JcodeClient,
    working_dir: Option<String>,
    model: Option<&str>,
    effort: Option<ReasoningEffort>,
    fallback: Option<&mut dyn ChildFallback>,
    task: &str,
    read_only: bool,
    gate: &dyn Fn() -> Result<(), String>,
    timeout: Duration,
    parent_cancelled: &dyn Fn() -> bool,
    observer: &(dyn Fn(ChildObservation) + Sync),
    work: &Work,
) -> Result<SubagentOutcome, String> {
    let options = jcode_sdk::CreateSessionOptions {
        working_dir,
        read_only,
        ..Default::default()
    };
    gate()?;
    let child = client
        .create_session_with_options(options)
        .map_err(|e| format!("could not create the child session: {e}"))?;
    let child_ref = child.session_id.clone();
    // A child gets no tool that EHT blocks either; without that, no task.
    let result = block_tools(client, &child_ref, work.of_loop()).and_then(|()| {
        let mut usage = Usage {
            client,
            child_ref: &child_ref,
            events: client.events(Some(&child_ref)),
            meter: Meter::default(),
            separate_cache: None,
            done: false,
            work,
        };
        let outcome = drive_child(
            client,
            &child_ref,
            model,
            effort,
            fallback,
            task,
            timeout,
            parent_cancelled,
            observer,
            &mut usage,
        );
        usage.finish();
        outcome
    });
    // Best-effort: the runtime sweeps archived sessions; a failure here must
    // never fail the parent's task.
    let _ = client.archive_session(&child_ref);
    result
}

/// Take the blocked tools from a child and see that they are gone.
fn block_tools(client: &JcodeClient, child_ref: &str, of_loop: bool) -> Result<(), String> {
    let blocked = crate::tools::blocked(of_loop);
    let failed =
        |e: jcode_sdk::Error| format!("could not configure the child session's tools: {e}");
    client
        .configure_tools(
            child_ref,
            jcode_sdk::ToolConfiguration {
                enabled: None,
                disabled: blocked.iter().map(ToString::to_string).collect(),
                custom: Vec::new(),
            },
        )
        .map_err(failed)?;
    let listed = crate::app::held::list_tools(client, child_ref).map_err(failed)?;
    match listed.iter().find(|t| blocked.contains(&t.name.as_str())) {
        Some(tool) => Err(format!(
            "the jcode harness left the blocked tool {} enabled",
            tool.name
        )),
        None => Ok(()),
    }
}

/// What a workflow or subagent consumer observes about a child turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChildObservation {
    /// The first output delta arrived: a prompt-cache leader is now readable.
    OutputBegan,
    /// The child runs on a fallback model; its report goes on at this byte.
    Switched {
        /// The model it is on now.
        model: String,
        /// Where this model's text starts.
        report_from: usize,
    },
    /// The child did something and fallback cannot finish it: the task must not
    /// run again.
    GaveUp,
    /// A tool call changed state.
    Tool {
        /// The call correlation id.
        call_id: String,
        /// The tool name.
        name: String,
        /// Whether it is running, finished, or failed.
        state: ChildToolState,
    },
}

/// Lifecycle state of one tool call in a child session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildToolState {
    /// Executing right now.
    Running,
    /// Finished successfully.
    Done,
    /// Finished with an error.
    Failed,
}

/// The attempts of one child with fallback, read as turns of the parent are.
struct Attempts<'a> {
    models: &'a mut dyn ChildFallback,
    turn: TurnAccumulator,
    /// It showed text or ran a tool.
    acted: bool,
    /// The task is in its transcript.
    accepted: bool,
    /// An attempt failed.
    failed: bool,
}

impl Attempts<'_> {
    /// `Some` is the failure that ended the attempt.
    fn read(&mut self, event: &ApiEvent) -> Option<String> {
        self.accepted |= matches!(event, ApiEvent::MessageAccepted { .. });
        match self.turn.push(event.clone())? {
            StreamChunk::Error(failure) => return Some(failure),
            StreamChunk::Delta {
                category: VisibilityCategory::UserOutput,
                ..
            }
            | StreamChunk::Tool(_)
            | StreamChunk::ToolCall { .. } => {
                self.acted = true;
                self.models.answering();
            }
            StreamChunk::Done(_) => self.models.answering(),
            _ => {}
        }
        None
    }

    /// See [`ChildFallback::recover`].
    fn recover(
        &mut self,
        child_ref: &str,
        events: &EventStream,
        failure: &str,
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, String> {
        self.failed = true;
        self.turn = TurnAccumulator::default();
        let progress = (self.acted, self.accepted);
        self.models
            .recover(child_ref, events, failure, progress, stopped)
    }

    fn report_switch(&self, observer: &dyn Fn(ChildObservation), report_from: usize) {
        if let Some(model) = self.models.switched_to() {
            observer(ChildObservation::Switched {
                model: model.to_string(),
                report_from,
            });
        }
    }
}

/// What the parent gets when a child that did something cannot go on.
fn partial_progress(observer: &dyn Fn(ChildObservation), why: &str, text: &str) -> String {
    observer(ChildObservation::GaveUp);
    let report: String = text.trim_end().chars().take(8192).collect();
    format!(
        "{PARTIAL_PROGRESS}: {why}\nIt already wrote text or ran tools. Partial report:\n{report}"
    )
}

/// Put the model and effort on the child. `Some` when fallback looks after it.
fn prepare_child<'a>(
    client: &JcodeClient,
    child_ref: &str,
    model: Option<&str>,
    effort: Option<ReasoningEffort>,
    fallback: Option<&'a mut dyn ChildFallback>,
    observer: &dyn Fn(ChildObservation),
) -> Result<Option<Attempts<'a>>, String> {
    if let Some(models) = fallback
        && models.start(child_ref)?
    {
        let attempts = Attempts {
            models,
            turn: TurnAccumulator::default(),
            acted: false,
            accepted: false,
            failed: false,
        };
        attempts.report_switch(observer, 0);
        return Ok(Some(attempts));
    }
    if let Some(model) = model {
        client
            .set_model(child_ref, model)
            .map_err(|e| format!("eht_subagent: could not set the child model: {e}"))?;
    }
    if let Some(effort) = effort {
        client
            .set_reasoning_effort(child_ref, effort.as_str())
            .map_err(|e| format!("eht_subagent: could not set the child effort: {e}"))?;
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
#[expect(clippy::too_many_lines, reason = "one loop over the events of a child")]
fn drive_child(
    client: &JcodeClient,
    child_ref: &str,
    model: Option<&str>,
    effort: Option<ReasoningEffort>,
    fallback: Option<&mut dyn ChildFallback>,
    task: &str,
    timeout: Duration,
    parent_cancelled: &dyn Fn() -> bool,
    observer: &(dyn Fn(ChildObservation) + Sync),
    usage: &mut Usage<'_>,
) -> Result<SubagentOutcome, String> {
    let mut attempts = prepare_child(client, child_ref, model, effort, fallback, observer)?;
    let events = client.events(Some(child_ref));
    client
        .send_message(child_ref, task, Vec::new(), None)
        .map_err(|e| format!("eht_subagent: could not send the task: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut text = String::new();
    let mut cancelled = false;
    let mut failure = None;
    let mut output_began = false;
    loop {
        if !cancelled && parent_cancelled() {
            let _ = client.cancel(child_ref);
            cancelled = true;
        }
        if Instant::now() > deadline {
            let _ = client.cancel(child_ref);
            // Also final once a model failed: the timeout covers every attempt.
            if !cancelled && attempts.as_ref().is_some_and(|a| a.failed && a.acted) {
                return Err(partial_progress(observer, "it ran out of time", &text));
            }
            return Ok(SubagentOutcome {
                text,
                cancelled: true,
                failure: failure.or_else(|| Some("timed out".to_string())),
            });
        }
        let event = events.next_timeout(POLL);
        usage.poll();
        if let Some(attempts) = &mut attempts
            && let Some(failure) = event.as_ref().and_then(|event| attempts.read(event))
            && !cancelled
            && !parent_cancelled()
        {
            let stopped = || parent_cancelled() || Instant::now() > deadline;
            match attempts.recover(child_ref, &events, &failure, &stopped) {
                Ok(true) => {
                    // Keep the next model's text apart from the failed one's.
                    if !text.is_empty() && !text.ends_with("\n\n") {
                        text.push_str("\n\n");
                    }
                    attempts.report_switch(observer, text.len());
                    continue;
                }
                Ok(false) if attempts.acted && !parent_cancelled() => {
                    return Err(partial_progress(observer, "it ran out of time", &text));
                }
                Ok(false) => {
                    return Ok(SubagentOutcome {
                        text,
                        cancelled: true,
                        failure: None,
                    });
                }
                Err(why) if attempts.acted => {
                    return Err(partial_progress(observer, &why, &text));
                }
                Err(why) => return Err(why),
            }
        }
        match event {
            Some(jcode_sdk::ApiEvent::TextDelta { text: delta, .. }) => {
                // Bounded report: a runaway child cannot grow memory without limit.
                if text.len() < 32 * 1024 {
                    text.push_str(&delta);
                }
                if !output_began {
                    output_began = true;
                    observer(ChildObservation::OutputBegan);
                }
            }
            Some(jcode_sdk::ApiEvent::ToolExec { call_id, name, .. }) => {
                observer(ChildObservation::Tool {
                    call_id,
                    name,
                    state: ChildToolState::Running,
                });
            }
            Some(jcode_sdk::ApiEvent::ToolDone {
                call_id,
                name,
                error,
                ..
            }) => {
                observer(ChildObservation::Tool {
                    call_id,
                    name,
                    state: if error.is_some() {
                        ChildToolState::Failed
                    } else {
                        ChildToolState::Done
                    },
                });
            }
            Some(jcode_sdk::ApiEvent::TurnDone { success, .. }) => {
                return Ok(SubagentOutcome {
                    text,
                    cancelled: cancelled || success == Some(false),
                    failure,
                });
            }
            Some(jcode_sdk::ApiEvent::Error { code, message }) => {
                failure.get_or_insert_with(|| format!("{code:?}: {message}"));
            }
            Some(jcode_sdk::ApiEvent::TurnStopped { message, .. }) => {
                failure.get_or_insert(message);
            }
            Some(_) | None => {}
        }
    }
}

/// Name of the subagent tool.
pub const EHT_SUBAGENT_TOOL: &str = "eht_subagent";

/// The `eht_subagent` tool definition; the handler owns slot accounting,
/// cancellation wiring, and the child lifecycle.
#[must_use]
pub fn subagent_tool(
    on_task: impl Fn(&str) -> Result<serde_json::Value, String> + Send + Sync + 'static,
) -> crate::tools::EhtTool {
    crate::tools::EhtTool {
        name: EHT_SUBAGENT_TOOL.to_string(),
        description: "Run a self-contained subtask in a separate agent session with the configured \
             subagent model, and return its final report. Use for independent, well-specified work \
             (exploration, focused implementation, review). The child cannot ask questions and has \
             no custom tools — write the task so it needs no clarification. Concurrent children are \
             capped; cancelling your own turn cancels them."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "Complete, self-contained instructions for the child."
                }
            },
            "required": ["task"]
        }),
        handler: std::sync::Arc::new(move |input| {
            let task = input
                .as_object()
                .and_then(|fields| fields.get("task"))
                .and_then(serde_json::Value::as_str)
                .filter(|task| !task.trim().is_empty())
                .ok_or_else(|| "eht_subagent: task must be a nonempty string".to_string())?;
            on_task(task)
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn slots_block_until_release() {
        let slots = std::sync::Arc::new(SubagentSlots::new(1));
        slots.acquire(&|| false).unwrap();
        // A second acquire blocks while the cap is exhausted.
        let clone = std::sync::Arc::clone(&slots);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            clone.acquire(&|| false).unwrap();
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "acquire must block at the cap"
        );
        slots.release();
        assert!(
            rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "acquire must unblock after release"
        );
        handle.join().unwrap();
    }

    #[test]
    fn slot_wait_cancels() {
        let slots = SubagentSlots::new(0);
        let error = slots.acquire(&|| true).err().unwrap();
        assert!(error.contains("cancelled"), "{error}");
    }
}
