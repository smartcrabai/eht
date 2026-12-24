//! Moves accepted user input to the model: into the running turn through soft
//! interrupts, or as the prompt of the next turn.
//!
//! The UI thread accepts an input synchronously, which fixes its order. Worker
//! threads then deliver whatever waits, so a delivery that comes too early or
//! too late finds nothing to do or leaves the input for the next chance.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use jcode_sdk::api::ApiEvent;
use jcode_sdk::{ErrorKind, EventStream, JcodeClient};
use serde_json::json;

use super::{
    ActiveRun, EVENT_POLL_INTERVAL, Inner, RunControl, TurnPrompt, expand_ultracode, lock,
};
use crate::input_queue::InputQueue;

/// How long the end of a turn waits for reports about inputs the daemon took.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// What the end of a turn left behind.
#[derive(Default)]
pub(super) struct Settled {
    /// An input reached the daemon just after the turn, so another one runs.
    pub(super) running_again: bool,
    /// Events of that turn read while waiting.
    pub(super) events: VecDeque<ApiEvent>,
}

impl Inner {
    pub(super) fn with_inputs<T>(
        &self,
        session_id: &str,
        change: impl FnOnce(&mut InputQueue) -> T,
    ) -> T {
        change(
            lock(&self.inputs)
                .entry(session_id.to_string())
                .or_default(),
        )
    }

    fn emit_inputs(&self, event: &str, session_id: &str, ids: &[String]) {
        if !ids.is_empty() {
            self.sink
                .emit(event, json!({"sessionId": session_id, "ids": ids}));
        }
    }

    pub(super) fn inputs_delivered(&self, session_id: &str, ids: &[String]) {
        self.emit_inputs("input.delivered", session_id, ids);
    }

    /// Give inputs that left the queue back to the composer.
    pub(super) fn return_inputs(
        &self,
        session_id: &str,
        take: impl FnOnce(&mut InputQueue) -> Vec<String>,
    ) {
        let ids = self.with_inputs(session_id, take);
        self.emit_inputs("input.returned", session_id, &ids);
    }

    /// Bring what waits to the running turn, or start a turn with it.
    pub(super) fn deliver_inputs(self: &Arc<Self>, session_id: &str) -> Result<()> {
        let control = lock(&self.runs)
            .get(session_id)
            .map(|run| Arc::clone(&run.control));
        if let Some(control) = control {
            // jcode can start another turn with an input that comes late.
            let workspace = self.require_session(session_id)?.workspace.path;
            if let Err(error) = self.require_trust(&workspace) {
                self.return_inputs(session_id, InputQueue::take_waiting);
                return Err(error);
            }
            self.steer(session_id, &control);
            return Ok(());
        }
        // Whoever clears these starts a turn that takes the inputs, or calls
        // this again.
        if lock(&self.plan_approvals).contains_key(session_id)
            || lock(&self.restoring).contains(session_id)
        {
            return Ok(());
        }
        if !self.with_inputs(session_id, |queue| queue.is_waiting()) {
            return Ok(());
        }
        let started = self
            .ensure_no_skill_run(session_id)
            .and_then(|()| self.start_turn(session_id, TurnPrompt::Inputs));
        if started.is_err() {
            self.return_inputs(session_id, InputQueue::take_waiting);
        }
        started
    }

    /// The turn's message is sent: let inputs in, starting with waiting ones.
    pub(super) fn open_steering(&self, session_id: &str, control: &RunControl) {
        *lock(&control.steering) = true;
        self.steer(session_id, control);
    }

    /// Queue waiting inputs on the running turn. They stay with EHT when the
    /// bridge cannot report their injection, and go out as the next turn.
    fn steer(&self, session_id: &str, control: &RunControl) {
        // Held across the requests: the end of the turn closes steering first
        // and must not overlook a request that is still on its way.
        let open = lock(&control.steering);
        let Some((client, native_ref)) = control.connection().filter(|(client, _)| {
            *open && !control.is_cancelled() && client.supports("soft_interrupt_ids")
        }) else {
            return;
        };
        if self
            .require_session(session_id)
            .and_then(|session| self.require_trust(&session.workspace.path))
            .is_err()
        {
            // They go out as the next turn, which says why it is refused.
            return;
        }
        while let Some((id, text)) = self.with_inputs(session_id, InputQueue::steer) {
            let text = expand_ultracode(&text);
            let sent =
                client.soft_interrupt_with_id(&native_ref, &text, Vec::new(), false, Some(&id));
            if let Err(error) = sent {
                tracing::warn!(%error, session_id, "could not queue an input on the running turn");
                // Only a reply proves that the daemon did not take the input.
                // Otherwise the end of the turn asks what became of it.
                if matches!(error.kind, ErrorKind::Harness(_)) {
                    self.with_inputs(session_id, |queue| queue.unsteer(&[id]));
                }
                return;
            }
            self.with_inputs(session_id, |queue| queue.held(&id));
        }
    }

    /// Stop steering and take back every input the daemon has not injected.
    /// Returns the ids the daemon no longer holds.
    pub(super) fn close_steering(&self, session_id: &str, control: &RunControl) -> Vec<String> {
        *lock(&control.steering) = false;
        let ids = self.with_inputs(session_id, |queue| queue.steered());
        let Some((client, native_ref)) = control.connection().filter(|_| !ids.is_empty()) else {
            return Vec::new();
        };
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        match client.cancel_soft_interrupts_by_id(&native_ref, &ids) {
            Ok((cancelled, not_queued)) => {
                self.with_inputs(session_id, |queue| queue.unsteer(&cancelled));
                not_queued
            }
            Err(error) => {
                tracing::warn!(%error, session_id, "could not take back queued inputs");
                Vec::new()
            }
        }
    }

    /// The daemon took these inputs, but no report about them came.
    pub(super) fn inputs_taken(&self, session_id: &str, ids: &[String]) {
        let delivered = self.with_inputs(session_id, |queue| queue.gone(ids));
        self.inputs_delivered(session_id, &delivered);
    }

    /// Decide the fate of every steered input at the end of a turn. One the
    /// daemon no longer holds was injected, and the report is on its way.
    /// `stopped` says that the end of the turn itself is still to come.
    pub(super) fn settle_inputs(
        &self,
        session_id: &str,
        control: &RunControl,
        client: &JcodeClient,
        events: &EventStream,
        mut stopped: bool,
    ) -> Settled {
        let taken = self.close_steering(session_id, control);
        let cancelled = control.is_cancelled();
        let failed = stopped;
        let mut settled = Settled::default();
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        // The daemon refuses a message until an interrupted turn has ended.
        while Instant::now() < deadline
            && ((stopped && cancelled)
                || !self.with_inputs(session_id, |queue| queue.steered().is_empty()))
        {
            match events.next_timeout(EVENT_POLL_INTERVAL) {
                Some(ApiEvent::SoftInterruptInjected {
                    client_ids, point, ..
                }) => {
                    settled.running_again |= self.input_injected(session_id, &client_ids, &point);
                }
                Some(ApiEvent::TurnDone { .. }) if stopped => stopped = false,
                Some(event) => settled.events.push_back(event),
                None if client.is_closed() => break,
                None => {}
            }
        }
        self.inputs_taken(session_id, &taken);
        // Unknown whether the model saw the rest. The user decides; sending
        // them again unasked could deliver them twice. A turn that ends here
        // for good returns them together with the waiting ones, in order.
        if settled.running_again || !(failed || cancelled) {
            self.return_inputs(session_id, InputQueue::take_steered);
        }
        settled
    }

    /// Before EHT exits: the daemon outlives it and would inject what it still
    /// holds into a later turn. Does not wait for a daemon that hangs.
    pub(super) fn take_back_inputs(self: &Arc<Self>, runs: &[(String, ActiveRun)]) {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        for (session_id, run) in runs {
            if self.with_inputs(session_id, |queue| queue.steered().is_empty()) {
                continue;
            }
            let (inner, done) = (Arc::clone(self), done.clone());
            let (session_id, control) = (session_id.clone(), Arc::clone(&run.control));
            std::thread::spawn(move || {
                inner.close_steering(&session_id, &control);
                drop(done);
            });
        }
        drop(done);
        // Ends early when every thread has dropped its sender.
        let _ = wait.recv_timeout(SHUTDOWN_TIMEOUT);
        lock(&self.inputs).clear();
    }

    /// Fold an injection report; true when it started a new turn.
    pub(super) fn input_injected(&self, session_id: &str, ids: &[String], point: &str) -> bool {
        let delivered = self.with_inputs(session_id, |queue| queue.injected(ids));
        self.inputs_delivered(session_id, &delivered);
        point == "turn_start" && !delivered.is_empty()
    }
}
