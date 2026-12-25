//! Model fallback (ADR-0027): when a turn fails for a reason another model can
//! fix, continue it on the next model of `models.fallback`.
//!
//! The shared rules (which failures count, the cooldown, the next step) come
//! from `jcode-fallback`. What is EHT's own: it never continues by itself once
//! the request showed text or ran a tool, it never sends a prompt twice, and it
//! reapplies the turn's Plan Mode before every attempt.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use jcode_fallback::{
    FailedAttempt, NextAction, RetryClass, classify_retryable, failure_detail, is_auth_failure,
    next_action,
};
use jcode_sdk::api::ApiEvent;
use jcode_sdk::{EventStream, JcodeClient};
use serde_json::json;

use super::{EVENT_POLL_INTERVAL, Inner, RunControl, apply_effort, configure_session_tools};
use crate::config::Config;
use crate::models::{self, ModelSpec};
use crate::tools::{EhtTool, Question};
use crate::types::{ReasoningEffort, Session};

const MAX_RETRIES: usize = 5;
const BASE_DELAY_MS: u64 = 500;
const MAX_DELAY_MS: u64 = 60_000;

/// How jcode words a turn it did not send: it holds a provider for a while
/// after a rate limit or a login failure, and fails its other models at once.
const HELD: &str = "No tokens/providers left:";
const HELD_AGE: &str = "(runtime-error, ";
const HOLD: Duration = Duration::from_mins(5);

/// How long the end of a failed attempt may take to arrive.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

const STOP_CHOICE: &str = "Stop here";

/// The fallback state of one turn.
pub(super) struct Fallback {
    session_id: String,
    /// The request's own model, then the configured ones.
    chain: Vec<String>,
    /// The effort of each entry's spec, in the same order.
    efforts: Vec<Option<ReasoningEffort>>,
    /// The config the turn started with.
    config: Config,
    current: usize,
    next: usize,
    /// Retries already spent on the current model.
    attempts: usize,
    /// Text or a tool call of this request was shown.
    pub(super) acted: bool,
    /// The prompt is in the transcript: continue it, never send it again.
    pub(super) accepted: bool,
    /// The prompt of the step that is running.
    pub(super) prompt: String,
    /// Models jcode failed without sending to, not yet reported.
    held: Vec<String>,
    tools: Arc<[EhtTool]>,
    plan_mode: bool,
}

/// What became of a failed attempt.
pub(super) enum Recovery {
    /// Another attempt is on its way; its events follow.
    Resumed,
    /// Nothing more to try: show this.
    Failed(String),
    /// The user interrupted, declined, or typed something new.
    Stopped(Option<String>),
}

impl Fallback {
    /// `None` without `models.fallback`: the turn then runs as it always did.
    pub(super) fn new(
        session_id: &str,
        primary: ModelSpec,
        config: &Config,
        prompt: &str,
        tools: Arc<[EhtTool]>,
        plan_mode: bool,
    ) -> Option<Self> {
        let configured = config.models.fallback.as_deref().unwrap_or_default();
        let mut chain = vec![primary.model];
        let mut efforts = vec![primary.effort];
        for spec in configured {
            if !chain.contains(&spec.model) {
                chain.push(spec.model.clone());
                efforts.push(spec.effort);
            }
        }
        (!configured.is_empty()).then(|| Self {
            session_id: session_id.to_string(),
            chain,
            efforts,
            config: config.clone(),
            current: 0,
            next: 1,
            attempts: 0,
            acted: false,
            accepted: false,
            prompt: prompt.to_string(),
            held: Vec::new(),
            tools,
            plan_mode,
        })
    }

    fn model(&self) -> &str {
        &self.chain[self.current]
    }

    /// What the footer says beside a model that is not the request's own.
    pub(super) fn note(&self) -> Option<&'static str> {
        (self.current > 0).then_some("fallback")
    }

    /// The attempt ended well; `step` is the message of a following skill step.
    pub(super) fn answered(&mut self, step: Option<&str>) {
        self.attempts = 0;
        if let Some(step) = step {
            step.clone_into(&mut self.prompt);
            self.accepted = false;
        }
    }

    /// One line for every model jcode skipped since the last one.
    fn take_held(&mut self) -> Option<String> {
        if self.held.is_empty() {
            return None;
        }
        let skipped = std::mem::take(&mut self.held).join(", ");
        Some(format!(
            "Skipped {skipped}: jcode is holding their provider after the failure."
        ))
    }
}

/// The model the runtime is on, as `/model` would name it.
pub(super) fn runtime_model(client: &JcodeClient, native_ref: &str) -> Result<Option<String>> {
    let runtime = client.get_runtime_info(native_ref)?;
    Ok(runtime
        .model
        .as_deref()
        .map(|model| models::current_spec(&runtime.routes, model, runtime.auth_method.as_deref())))
}

/// Minutes, rounded up, at least one.
fn minutes(duration: Duration) -> u64 {
    duration.as_secs().div_ceil(60).max(1)
}

/// How much longer jcode holds the provider, going by the age in its message.
fn held_for(message: &str) -> Duration {
    let age = message
        .rsplit_once(HELD_AGE)
        .and_then(|(_, rest)| rest.split_once(" ago)"))
        .map_or(0, |(age, _)| {
            let mut total = 0;
            let mut number = 0;
            for ch in age.chars() {
                if let Some(digit) = ch.to_digit(10) {
                    number = number * 10 + u64::from(digit);
                    continue;
                }
                total += number
                    * match ch {
                        'h' => 3_600,
                        'm' => 60,
                        's' => 1,
                        _ => 0,
                    };
                number = 0;
            }
            total
        });
    HOLD.saturating_sub(Duration::from_secs(age))
}

impl Inner {
    pub(super) fn notice(&self, session_ref: &str, text: impl Into<String>) {
        self.sink.emit(
            "stream",
            json!({"sessionRef": session_ref, "notice": true, "text": text.into()}),
        );
    }

    /// Before the first attempt: skip a model that still rests. Sets the model
    /// only when it is not the request's own.
    pub(super) fn start_fallback(
        &self,
        client: &JcodeClient,
        session: &Session,
        native_ref: &str,
        fallback: &mut Fallback,
    ) -> Result<()> {
        let Some(left) = self.cooldowns.remaining(fallback.model()) else {
            // A Session without a model is already on the runtime's own.
            let switch = session.model.is_some();
            return self.use_model(client, session, native_ref, fallback, switch);
        };
        let resting = fallback.model().to_string();
        let Some(index) =
            self.cooldowns
                .next_candidate(&fallback.chain, &mut fallback.next, |_| true)
        else {
            let all: Vec<_> = fallback
                .chain
                .iter()
                .filter_map(|model| {
                    let left = self.cooldowns.remaining(model)?;
                    Some(format!("{model} ({} min)", minutes(left)))
                })
                .collect();
            anyhow::bail!(
                "Every model is resting: {}. Nothing was sent.",
                all.join(", ")
            );
        };
        self.remember_runtime_model(client, session, native_ref)?;
        fallback.current = index;
        self.use_model(client, session, native_ref, fallback, true)?;
        self.notice(
            native_ref,
            format!(
                "{resting} is resting ({} min left). Using {}.",
                minutes(left),
                fallback.model()
            ),
        );
        Ok(())
    }

    /// Set the current model, unless the runtime is on it, and its effort,
    /// going on to the next one while jcode refuses either. Nothing was sent to
    /// a refused one, so it does not rest.
    fn use_model(
        &self,
        client: &JcodeClient,
        session: &Session,
        native_ref: &str,
        fallback: &mut Fallback,
        mut switch: bool,
    ) -> Result<()> {
        loop {
            let set = if switch {
                client.set_model(native_ref, fallback.model())
            } else {
                Ok(())
            };
            let applied = set.map_err(anyhow::Error::from).and_then(|()| {
                // Read anew: an earlier attempt changed what was sent.
                let Some(stored) = self.sessions.get(&session.id) else {
                    return Ok(());
                };
                let attempt = Session {
                    model_effort: fallback.efforts[fallback.current],
                    ..stored
                };
                apply_effort(self, client, native_ref, &attempt, &fallback.config)
            });
            let Err(error) = applied else {
                return Ok(());
            };
            switch = true;
            let refused = fallback.model().to_string();
            let Some(index) =
                self.cooldowns
                    .next_candidate(&fallback.chain, &mut fallback.next, |_| true)
            else {
                return Err(error);
            };
            self.remember_runtime_model(client, session, native_ref)?;
            fallback.current = index;
            self.notice(
                native_ref,
                format!(
                    "{refused} cannot be used: {error}. Using {}.",
                    fallback.model()
                ),
            );
        }
    }

    /// A Session without a model of its own returns to the runtime's one after
    /// a switch, so that model is written down before the first switch.
    pub(super) fn remember_runtime_model(
        &self,
        client: &JcodeClient,
        session: &Session,
        native_ref: &str,
    ) -> Result<()> {
        let recorded = self
            .sessions
            .get(&session.id)
            .is_none_or(|now| now.model.is_some() || now.runtime_model.is_some());
        if recorded {
            return Ok(());
        }
        if let Some(model) = runtime_model(client, native_ref)? {
            self.sessions.set_runtime_model(&session.id, model)?;
        }
        Ok(())
    }

    /// Report skipped models once the new one answers.
    pub(super) fn report_held(&self, session_ref: &str, fallback: &mut Fallback) {
        if let Some(line) = fallback.take_held() {
            self.notice(
                session_ref,
                format!("Now using {}. {line}", fallback.model()),
            );
        }
    }

    /// Read the rest of a failed attempt, so that its end is not taken for the
    /// end of the next one. `read` are its events already taken.
    fn drain_attempt(client: &JcodeClient, events: &EventStream, read: &VecDeque<ApiEvent>) {
        if read
            .iter()
            .any(|event| matches!(event, ApiEvent::TurnDone { .. }))
        {
            return;
        }
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while Instant::now() < deadline && !client.is_closed() {
            if matches!(
                events.next_timeout(EVENT_POLL_INTERVAL),
                Some(ApiEvent::TurnDone { .. })
            ) {
                break;
            }
        }
    }

    /// Decide what follows the failure `message`, and send the next attempt.
    #[expect(
        clippy::too_many_arguments,
        reason = "the next attempt needs the whole context of the failed one"
    )]
    pub(super) fn recover(
        self: &Arc<Self>,
        session_id: &str,
        control: &RunControl,
        client: &JcodeClient,
        native_ref: &str,
        events: &EventStream,
        read: &VecDeque<ApiEvent>,
        fallback: &mut Fallback,
        message: &str,
    ) -> Result<Recovery> {
        Self::drain_attempt(client, events, read);
        if control.is_cancelled() {
            return Ok(Recovery::Stopped(None));
        }
        let held = message.contains(HELD);
        if is_auth_failure(message) {
            let login = runtime_login(client, native_ref)?;
            return Ok(Recovery::Failed(format!(
                "Run `eht login{login}`: the login was rejected. Not switching models.\n{message}"
            )));
        }
        // A held model was not sent to: go on whatever first put it on hold.
        let Some(class) = classify_retryable(message).or(held.then_some(RetryClass::RateLimit))
        else {
            return Ok(Recovery::Failed(message.to_string()));
        };
        let failed = fallback.model().to_string();
        // Only a model that was really sent to rests.
        let cool = class.cools_down() && !held;
        if held {
            fallback.held.push(failed.clone());
        }
        let mut index = None;
        if held || fallback.acted {
            index = self
                .cooldowns
                .next_candidate(&fallback.chain, &mut fallback.next, |_| true);
        } else {
            let attempt = FailedAttempt {
                class,
                message,
                attempts: fallback.attempts,
                max_retries: MAX_RETRIES,
                switching_blocked: false,
                base_delay_ms: BASE_DELAY_MS,
                max_delay_ms: MAX_DELAY_MS,
            };
            match next_action(&attempt, || {
                self.cooldowns
                    .next_candidate(&fallback.chain, &mut fallback.next, |_| true)
            }) {
                NextAction::Switch(next) => index = Some(next),
                NextAction::Backoff(delay) => {
                    fallback.attempts += 1;
                    self.notice(
                        native_ref,
                        format!(
                            "{failed}: {} ({}). Retrying in {}s · Esc to stop",
                            class.label(),
                            failure_detail(class, message),
                            delay.as_secs().max(1)
                        ),
                    );
                    if let Some(stopped) = self.wait(session_id, control, delay, &failed) {
                        return Ok(stopped);
                    }
                    return self.resume(control, client, native_ref, fallback);
                }
                NextAction::GiveUp => {}
            }
        }
        if cool {
            self.cooldowns.start(&failed);
        }
        let Some(index) = index else {
            return Ok(Recovery::Failed(Self::exhausted(fallback, held, message)));
        };
        let to = fallback.chain[index].clone();
        if fallback.acted {
            if !self.ask_to_continue(session_id, &failed, class, &to) {
                let report = (!control.is_cancelled()).then(|| message.to_string());
                return Ok(Recovery::Stopped(report));
            }
        } else if !held {
            self.notice(
                native_ref,
                format!(
                    "{failed}: {} ({}). Switching to {to} · Esc to stop",
                    class.label(),
                    failure_detail(class, message)
                ),
            );
        }
        if control.is_cancelled() {
            return Ok(Recovery::Stopped(None));
        }
        if let Some(session) = self.sessions.get(session_id) {
            self.remember_runtime_model(client, &session, native_ref)?;
        }
        fallback.current = index;
        fallback.attempts = 0;
        self.resume(control, client, native_ref, fallback)
    }

    fn exhausted(fallback: &mut Fallback, held: bool, message: &str) -> String {
        let skipped = fallback
            .take_held()
            .map_or_else(String::new, |line| line + "\n");
        if held {
            format!(
                "{skipped}No model left to try. Add a model of another provider to \
                 models.fallback, or try again in about {} min.",
                minutes(held_for(message))
            )
        } else {
            format!("{skipped}{message}")
        }
    }

    /// Wait out a backoff. Returns how the turn ends if it must not go on.
    fn wait(
        &self,
        session_id: &str,
        control: &RunControl,
        delay: Duration,
        failed: &str,
    ) -> Option<Recovery> {
        let deadline = Instant::now() + delay;
        while Instant::now() < deadline {
            if control.is_cancelled() {
                return Some(Recovery::Stopped(None));
            }
            if self.with_inputs(session_id, |queue| queue.is_waiting()) {
                return Some(Recovery::Stopped(Some(format!(
                    "Stopped retrying {failed}: taking your new input."
                ))));
            }
            std::thread::sleep(EVENT_POLL_INTERVAL.min(delay));
        }
        None
    }

    /// The request already did something: the user decides.
    fn ask_to_continue(
        self: &Arc<Self>,
        session_id: &str,
        failed: &str,
        class: RetryClass,
        to: &str,
    ) -> bool {
        let go = format!("Continue with {to}");
        let question = format!(
            "{failed}: {}. Not switching by itself: a tool could run twice.",
            class.label()
        );
        let wait = *super::lock(&self.question_wait);
        loop {
            let question = Question {
                question: question.clone(),
                options: Some(vec![go.clone(), STOP_CHOICE.to_string()]),
            };
            match self.ask_question_inner(session_id, question, wait, None, None) {
                Ok(Some(answer)) => return answer == go,
                Ok(None) => {}
                Err(_) => return false,
            }
        }
    }

    /// Put the current model and the turn's tools in place and send: the prompt
    /// if the transcript does not have it, else a request to go on.
    fn resume(
        &self,
        control: &RunControl,
        client: &JcodeClient,
        native_ref: &str,
        fallback: &mut Fallback,
    ) -> Result<Recovery> {
        if control.is_cancelled() {
            return Ok(Recovery::Stopped(None));
        }
        let Some(session) = self.sessions.get(&fallback.session_id) else {
            return Ok(Recovery::Stopped(None));
        };
        self.require_trust(&session.workspace.path)?;
        self.use_model(client, &session, native_ref, fallback, true)?;
        configure_session_tools(client, native_ref, &fallback.tools, fallback.plan_mode)?;
        let runtime = client.get_runtime_info(native_ref)?;
        self.remember_provider(&session.id, runtime.provider.as_deref());
        self.sink.emit(
            "runtime.info",
            json!({
                "sessionRef": native_ref,
                "provider": runtime.provider,
                "model": runtime.model,
                "effort": runtime.reasoning_effort,
                "planMode": fallback.plan_mode,
                "note": fallback.note(),
            }),
        );
        let sent = if fallback.accepted {
            control.send_continuation()?
        } else {
            control.send_step(&fallback.prompt)?
        };
        Ok(if sent {
            Recovery::Resumed
        } else {
            Recovery::Stopped(None)
        })
    }
}

/// ` <provider>` for `eht login`, empty when the runtime names no known login.
fn runtime_login(client: &JcodeClient, native_ref: &str) -> Result<String> {
    let runtime = client.get_runtime_info(native_ref)?;
    Ok(models::login_of(
        &runtime.routes,
        runtime.model.as_deref().unwrap_or_default(),
        runtime.auth_method.as_deref(),
    )
    .map_or_else(String::new, |login| format!(" {login}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hold_left_comes_from_the_age_in_the_message() {
        let held = |age: &str| format!("No tokens/providers left: x {HELD_AGE}{age} ago)");
        assert_eq!(held_for(&held("2s")), Duration::from_secs(298));
        assert_eq!(held_for(&held("1m 30s")), Duration::from_secs(210));
        assert_eq!(held_for(&held("9m")), Duration::ZERO);
        assert_eq!(held_for("no age at all"), HOLD);
        assert_eq!(minutes(held_for(&held("2s"))), 5);
        assert_eq!(minutes(Duration::ZERO), 1);
    }
}
