//! `eht_monitor` in the app (ADR-0033): who may start a monitor, the approval,
//! and the notifications on their way to the model.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use super::{Approval, EhtApp, Inner, lock, no_answer_yet};
use crate::config::DefaultMode;
use crate::monitor::{self, EHT_MONITOR_TOOL, Notification, PER_HOUR, Request, TOTAL, View};
use crate::tools::Question;

const ALLOW: &str = "Allow";

/// `text` with what could hide or reorder it written out, lines kept.
fn visible(text: &str) -> String {
    text.split('\n')
        .map(|line| crate::trust::printable(line).replace("\\\\", "\\"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn consent_question(request: &Request, extends: Option<&str>) -> Question {
    let what = extends.map_or_else(
        || "Allow eht_monitor to run a command?".to_string(),
        |id| format!("Extend monitor {id}?"),
    );
    Question {
        question: format!(
            "{what}\n{}\n$ {}\nDeadline: {} minutes from now · at most {PER_HOUR} notifications \
             an hour and {TOTAL} in all.\nThe lines it prints are sent to the model.",
            visible(&request.description),
            visible(&request.command),
            request.minutes,
        ),
        options: Some(vec![ALLOW.to_string(), "Deny".to_string()]),
    }
}

impl Inner {
    /// Why the turn under way in `session_id` must not start a monitor.
    fn monitor_refusal(&self, session_id: &str) -> Result<(), String> {
        const PLANNING: &str =
            "eht_monitor: not available while planning, when nothing may be written";
        {
            let runs = lock(&self.runs);
            let run = runs
                .get(session_id)
                .ok_or_else(|| "eht_monitor: no turn is under way".to_string())?;
            if run.control.is_cancelled() {
                return Err("eht_monitor: cancelled".to_string());
            }
            if run.control.of_loop {
                return Err(
                    "eht_monitor: not available in a /loop turn: the turns a monitor \
                            causes would not count against the loop's budget"
                        .to_string(),
                );
            }
            if run.control.planning.load(Ordering::Relaxed) {
                return Err(PLANNING.to_string());
            }
        }
        let plan_mode = lock(&self.plan_modes).get(session_id) == Some(&true);
        let plangoal = self
            .mode_of(session_id)
            .map_err(|error| format!("eht_monitor: {error:#}"))?
            == DefaultMode::PlanGoal;
        if plan_mode || (plangoal && self.ensure_no_skill_run(session_id).is_ok()) {
            return Err(PLANNING.to_string());
        }
        Ok(())
    }

    /// The `eht_monitor` handler. Every start and every extension asks.
    pub(super) fn run_monitor_tool(
        self: &Arc<Self>,
        session_id: &str,
        request: &Request,
    ) -> Result<Value, String> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| format!("eht_monitor: unknown session {session_id}"))?;
        let workspace = &session.workspace.path;
        let allowed = || {
            self.monitor_refusal(session_id)?;
            self.require_trust(workspace)
                .map_err(|error| format!("eht_monitor: {error:#}"))
        };
        allowed()?;
        let call = format!("{EHT_MONITOR_TOOL} {request:?}");
        // What the question asked about: `<generation> [<monitor to extend>]`.
        let (question, asked) = if let Some(waiting) = self.waiting_approval(session_id, &call) {
            waiting
        } else {
            let extends = self.monitors.find(session_id, &request.command);
            if extends.is_none() && !self.monitors.has_room() {
                return Err(monitor::full());
            }
            let asked = format!(
                "{} {}",
                self.monitors.generation(),
                extends.as_deref().unwrap_or_default()
            );
            (consent_question(request, extends.as_deref()), asked)
        };
        let approval = Approval {
            call,
            log: asked.clone(),
            consent: true,
        };
        let Some(answer) = self.ask_approval(session_id, question, None, approval)? else {
            return Ok(json!(no_answer_yet(EHT_MONITOR_TOOL)));
        };
        if answer != ALLOW {
            return Err("eht_monitor: the user did not allow it".to_string());
        }
        // The user may have taken a while.
        allowed()?;
        let (generation, extends) = asked.split_once(' ').unwrap_or((&asked, ""));
        let generation = generation.parse().unwrap_or(u64::MAX);
        let id = if extends.is_empty() {
            let id = self.monitors.start(
                session_id,
                &session.native_ref,
                workspace,
                request,
                generation,
            )?;
            self.emit_monitor(
                &session.native_ref,
                &format!(
                    "Monitor {id} started: {} · deadline in {} min",
                    request.description, request.minutes
                ),
            );
            id
        } else {
            if generation != self.monitors.generation()
                || !self.monitors.extend(extends, request.minutes)
            {
                return Err(format!("eht_monitor: monitor {extends} ended meanwhile"));
            }
            self.emit_monitor(
                &session.native_ref,
                &format!(
                    "Monitor {extends} extended: deadline in {} min",
                    request.minutes
                ),
            );
            extends.to_string()
        };
        Ok(json!({
            "ok": true,
            "id": id,
            "deadlineMinutes": request.minutes,
            "note": "Its output arrives as later messages; do not wait or poll for it.",
        }))
    }

    fn emit_monitor(&self, session_ref: &str, text: &str) {
        self.sink.emit(
            "tool.monitor",
            json!({"sessionRef": session_ref, "text": text}),
        );
    }

    /// Give back what stopped monitors still have in an input queue.
    fn drop_notifications(&self, monitors: &[String]) {
        let sessions: Vec<String> = lock(&self.inputs).keys().cloned().collect();
        for session_id in sessions {
            self.return_inputs(&session_id, |queue| queue.take_monitors(monitors));
        }
    }
}

impl EhtApp {
    /// What runs, for the status line and `/monitor`.
    pub(crate) fn monitor_views(&self) -> Vec<View> {
        self.inner.monitors.views()
    }

    /// The next notification of `session_id`, when a turn may start with it
    /// now: nothing under way, and not in the planning of `PlanGoal`.
    pub(crate) fn take_notification(&self, session_id: &str) -> Option<Notification> {
        let planning = self.inner.mode_of(session_id).ok()? == DefaultMode::PlanGoal;
        if planning || !self.is_idle(session_id) {
            return None;
        }
        self.inner.monitors.take(session_id)
    }

    /// Say that the input `input_id`, not accepted yet, is a notification of
    /// `monitor_id`.
    pub(crate) fn expect_notification(&self, input_id: &str, monitor_id: &str) {
        *lock(&self.inner.expected) = Some((
            input_id.to_string(),
            crate::input_queue::Origin::Monitor(monitor_id.into()),
        ));
    }

    /// `/monitor stop <id>`. False when there is no such monitor.
    pub(crate) fn stop_monitor(&self, id: &str) -> bool {
        let stopped = self.inner.monitors.stop(id, "/monitor stop");
        self.inner.drop_notifications(&[id.to_string()]);
        stopped
    }

    /// Stop every monitor and withdraw what waits for an approval.
    pub(crate) fn stop_monitors(&self, why: &'static str) {
        let ids = self.inner.monitors.stop_all(why);
        self.inner.drop_notifications(&ids);
    }
}
