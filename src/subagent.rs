//! EHT-owned subagents (PR8, ADR-0021): child SDK sessions with a dedicated
//! model, spawned through the `eht_subagent` tool. No swarm — the child is a
//! plain session in the user's shared runtime with no custom tools, so it
//! cannot nest. A global cap bounds concurrent children; cancelling the
//! parent turn cancels the child.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use jcode_sdk::JcodeClient;

use crate::types::ReasoningEffort;

/// Longest a child may run before it is cancelled as a backstop; the parent
/// turn's own cancellation is the primary control.
const SUBAGENT_TIMEOUT: Duration = Duration::from_mins(30);
/// Poll cadence for events, cancellation, and slot waits.
const POLL: Duration = Duration::from_millis(100);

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
pub fn run_subagent(
    client: &JcodeClient,
    working_dir: Option<String>,
    model: Option<&str>,
    effort: Option<ReasoningEffort>,
    task: &str,
    slots: &SubagentSlots,
    gate: &dyn Fn() -> Result<(), String>,
    parent_cancelled: &dyn Fn() -> bool,
) -> Result<SubagentOutcome, String> {
    slots.acquire(parent_cancelled)?;
    let _guard = SlotGuard(slots);
    run_child(
        client,
        working_dir,
        model,
        effort,
        task,
        gate,
        parent_cancelled,
    )
}

/// The slot returns even when the child driver panics.
struct SlotGuard<'a>(&'a SubagentSlots);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn run_child(
    client: &JcodeClient,
    working_dir: Option<String>,
    model: Option<&str>,
    effort: Option<ReasoningEffort>,
    task: &str,
    gate: &dyn Fn() -> Result<(), String>,
    parent_cancelled: &dyn Fn() -> bool,
) -> Result<SubagentOutcome, String> {
    run_child_session(
        client,
        working_dir,
        model,
        effort,
        task,
        false,
        gate,
        SUBAGENT_TIMEOUT,
        parent_cancelled,
        &|_| {},
    )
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
    task: &str,
    read_only: bool,
    gate: &dyn Fn() -> Result<(), String>,
    timeout: Duration,
    parent_cancelled: &dyn Fn() -> bool,
    observer: &(dyn Fn(ChildObservation) + Sync),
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
    let result = drive_child(
        client,
        &child_ref,
        model,
        effort,
        task,
        timeout,
        parent_cancelled,
        observer,
    );
    // Best-effort: the runtime sweeps archived sessions; a failure here must
    // never fail the parent's task.
    let _ = client.archive_session(&child_ref);
    result
}

/// What a workflow or subagent consumer observes about a child turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChildObservation {
    /// The first output delta arrived: a prompt-cache leader is now readable.
    OutputBegan,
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

#[allow(clippy::too_many_arguments)]
fn drive_child(
    client: &JcodeClient,
    child_ref: &str,
    model: Option<&str>,
    effort: Option<ReasoningEffort>,
    task: &str,
    timeout: Duration,
    parent_cancelled: &dyn Fn() -> bool,
    observer: &(dyn Fn(ChildObservation) + Sync),
) -> Result<SubagentOutcome, String> {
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
    let events = client.events(Some(child_ref));
    client
        .send_message(child_ref, task, Vec::new(), None)
        .map_err(|e| format!("eht_subagent: could not send the task: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut text = String::new();
    let mut cancelled = false;
    let mut output_began = false;
    loop {
        if !cancelled && parent_cancelled() {
            let _ = client.cancel(child_ref);
            cancelled = true;
        }
        if Instant::now() > deadline {
            let _ = client.cancel(child_ref);
            return Ok(SubagentOutcome {
                text,
                cancelled: true,
            });
        }
        match events.next_timeout(POLL) {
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
                });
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
