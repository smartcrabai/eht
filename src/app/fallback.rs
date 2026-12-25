//! Model fallback (ADR-0027): when a turn fails for a reason another model can
//! fix, continue it on the next model of `models.fallback`. Child sessions go
//! by the same rules with `models.subagent_fallback`.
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

use super::{
    EVENT_POLL_INTERVAL, Feed, Inner, RunControl, apply_effort, configure_session_tools, put_effort,
};
use crate::config::Config;
use crate::models::{self, ModelSpec};
use crate::subagent::ChildFallback;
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
    /// The key of the configured list, for advice to the user.
    list_key: &'static str,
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

/// What the rules say follows a failed attempt, of a turn or of a child.
enum Decision {
    /// Nothing more to try: show this.
    GiveUp(String),
    /// Try the same model again after `delay`.
    Retry { delay: Duration, notice: String },
    /// Go on with the entry `index` of the chain. There is no notice for a model
    /// jcode skipped.
    Switch {
        index: usize,
        failed: String,
        class: RetryClass,
        notice: Option<String>,
    },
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
    /// `None` with an empty list: the request then runs as it always did.
    pub(super) fn new(
        session_id: &str,
        primary: ModelSpec,
        configured: &[ModelSpec],
        config: &Config,
        prompt: &str,
        tools: Arc<[EhtTool]>,
        plan_mode: bool,
    ) -> Option<Self> {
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
            list_key: "models.fallback",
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
        let Some((resting, left)) = self.skip_resting(fallback)? else {
            // A Session without a model is already on the runtime's own.
            let switch = session.model.is_some();
            return self.use_model(client, session, native_ref, fallback, switch);
        };
        self.use_model(client, session, native_ref, fallback, true)?;
        self.notice(native_ref, rest_notice(&resting, left, fallback.model()));
        Ok(())
    }

    /// Move past a first model that rests; `Some` names it and the time left.
    fn skip_resting(&self, fallback: &mut Fallback) -> Result<Option<(String, Duration)>> {
        let Some(left) = self.cooldowns.remaining(fallback.model()) else {
            return Ok(None);
        };
        let resting = fallback.model().to_string();
        if !self.next_model(fallback) {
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
        }
        Ok(Some((resting, left)))
    }

    /// Take the next model of the chain that does not rest, if there is one.
    fn next_model(&self, fallback: &mut Fallback) -> bool {
        let next = self
            .cooldowns
            .next_candidate(&fallback.chain, &mut fallback.next, |_| true);
        if let Some(index) = next {
            fallback.current = index;
        }
        next.is_some()
    }

    /// Put the current model in place, going on to the next one while jcode
    /// refuses it or its effort. Nothing was sent to a refused one, so it does
    /// not rest. `put` is told whether to set the model; `say` reports.
    fn accepted_model(
        &self,
        fallback: &mut Fallback,
        mut switch: bool,
        say: &dyn Fn(String),
        put: &mut dyn FnMut(&Fallback, bool) -> Result<()>,
    ) -> Result<()> {
        while let Err(error) = put(fallback, switch) {
            switch = true;
            let refused = fallback.model().to_string();
            if !self.next_model(fallback) {
                return Err(error);
            }
            say(format!(
                "{refused} cannot be used: {error}. Using {}.",
                fallback.model()
            ));
        }
        Ok(())
    }

    /// Set the current model, unless the runtime is on it, and its effort.
    fn use_model(
        &self,
        client: &JcodeClient,
        session: &Session,
        native_ref: &str,
        fallback: &mut Fallback,
        switch: bool,
    ) -> Result<()> {
        let say = |line| self.notice(native_ref, line);
        self.accepted_model(fallback, switch, &say, &mut |fallback, switch| {
            if switch {
                // Only before leaving the request's own model.
                if fallback.current > 0 {
                    self.remember_runtime_model(client, session, native_ref)?;
                }
                client.set_model(native_ref, fallback.model())?;
            }
            // Read anew: an earlier attempt changed what was sent.
            let Some(stored) = self.sessions.get(&session.id) else {
                return Ok(());
            };
            let attempt = Session {
                model_effort: fallback.efforts[fallback.current],
                ..stored
            };
            apply_effort(self, client, native_ref, &attempt, &fallback.config)
        })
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
    fn drain_attempt(
        client: &JcodeClient,
        next: impl Fn(Duration) -> Option<ApiEvent>,
        read: &VecDeque<ApiEvent>,
    ) {
        if read
            .iter()
            .any(|event| matches!(event, ApiEvent::TurnDone { .. }))
        {
            return;
        }
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while Instant::now() < deadline && !client.is_closed() {
            if matches!(next(EVENT_POLL_INTERVAL), Some(ApiEvent::TurnDone { .. })) {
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
        events: &Feed,
        read: &VecDeque<ApiEvent>,
        fallback: &mut Fallback,
        message: &str,
    ) -> Result<Recovery> {
        Self::drain_attempt(client, |wait| events.next_timeout(wait), read);
        if control.is_cancelled() {
            return Ok(Recovery::Stopped(None));
        }
        match self.decide(client, native_ref, fallback, message)? {
            Decision::GiveUp(report) => Ok(Recovery::Failed(report)),
            Decision::Retry { delay, notice } => {
                let failed = fallback.model().to_string();
                self.notice(native_ref, format!("{notice} · Esc to stop"));
                let stopped = sleep_unless(delay, || {
                    if control.is_cancelled() {
                        Some(Recovery::Stopped(None))
                    } else if self.with_inputs(session_id, |queue| queue.is_waiting()) {
                        Some(Recovery::Stopped(Some(format!(
                            "Stopped retrying {failed}: taking your new input."
                        ))))
                    } else {
                        None
                    }
                });
                match stopped {
                    Some(stopped) => Ok(stopped),
                    None => self.resume(control, client, native_ref, fallback),
                }
            }
            Decision::Switch {
                index,
                failed,
                class,
                notice,
            } => {
                if fallback.acted {
                    let to = fallback.chain[index].clone();
                    if !self.ask_to_continue(session_id, &failed, class, &to) {
                        let report = (!control.is_cancelled()).then(|| message.to_string());
                        return Ok(Recovery::Stopped(report));
                    }
                } else if let Some(notice) = notice {
                    self.notice(native_ref, format!("{notice} · Esc to stop"));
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
        }
    }

    /// The rules for the failure `message`: which failures switch, the retries
    /// on the same model, and the cooldown of the one left behind.
    fn decide(
        &self,
        client: &JcodeClient,
        native_ref: &str,
        fallback: &mut Fallback,
        message: &str,
    ) -> Result<Decision> {
        let held = message.contains(HELD);
        if is_auth_failure(message) {
            let login = runtime_login(client, native_ref)?;
            return Ok(Decision::GiveUp(format!(
                "Run `eht login{login}`: the login was rejected. Not switching models.\n{message}"
            )));
        }
        // A held model was not sent to: go on whatever first put it on hold.
        let Some(class) = classify_retryable(message).or(held.then_some(RetryClass::RateLimit))
        else {
            return Ok(Decision::GiveUp(message.to_string()));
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
                    let notice = format!(
                        "{failed}: {} ({}). Retrying in {}s",
                        class.label(),
                        failure_detail(class, message),
                        delay.as_secs().max(1)
                    );
                    return Ok(Decision::Retry { delay, notice });
                }
                NextAction::GiveUp => {}
            }
        }
        if cool {
            self.cooldowns.start(&failed);
        }
        let Some(index) = index else {
            return Ok(Decision::GiveUp(Self::exhausted(fallback, held, message)));
        };
        let notice = (!held).then(|| {
            format!(
                "{failed}: {} ({}). Switching to {}",
                class.label(),
                failure_detail(class, message),
                fallback.chain[index]
            )
        });
        Ok(Decision::Switch {
            index,
            failed,
            class,
            notice,
        })
    }

    fn exhausted(fallback: &mut Fallback, held: bool, message: &str) -> String {
        let skipped = fallback
            .take_held()
            .map_or_else(String::new, |line| line + "\n");
        if held {
            format!(
                "{skipped}No model left to try. Add a model of another provider to \
                 {}, or try again in about {} min.",
                fallback.list_key,
                minutes(held_for(message))
            )
        } else {
            format!("{skipped}{message}")
        }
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
        configure_session_tools(
            client,
            native_ref,
            &fallback.tools,
            fallback.plan_mode,
            control.of_loop,
        )?;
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

fn rest_notice(resting: &str, left: Duration, using: &str) -> String {
    format!(
        "{resting} is resting ({} min left). Using {using}.",
        minutes(left)
    )
}

/// Wait out a backoff, or stop waiting as soon as `stop` gives a reason.
fn sleep_unless<T>(delay: Duration, stop: impl Fn() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + delay;
    while Instant::now() < deadline {
        if let Some(reason) = stop() {
            return Some(reason);
        }
        std::thread::sleep(EVENT_POLL_INTERVAL.min(delay));
    }
    None
}

/// The fallback of one child session: the parent's chain and rules, without the
/// question, since a child has nobody to ask.
pub(super) struct ChildModels<'a> {
    pub(super) inner: &'a Inner,
    pub(super) client: &'a JcodeClient,
    pub(super) config: &'a Config,
    /// The child's own spec; `None` is jcode's default model.
    pub(super) primary: Option<ModelSpec>,
    pub(super) task: &'a str,
    /// Where the notices show: the parent Session.
    pub(super) screen: &'a str,
    /// What the notices call the child.
    pub(super) who: &'static str,
    pub(super) gate: &'a dyn Fn() -> Result<(), String>,
    pub(super) state: Option<Fallback>,
    /// An effort override is on the child session.
    pub(super) effort_sent: bool,
}

impl ChildModels<'_> {
    /// `models.subagent_fallback`, else `models.fallback`.
    pub(super) fn list(config: &Config) -> &[ModelSpec] {
        let models = &config.models;
        models
            .subagent_fallback
            .as_deref()
            .or(models.fallback.as_deref())
            .unwrap_or_default()
    }

    fn say(&self, line: &str) {
        let line = format!("{}: {line}", self.who);
        tracing::warn!("{line}");
        self.inner.notice(self.screen, line);
    }

    /// Set the current model, if `switch`, and its effort on the child.
    fn put(
        &mut self,
        child_ref: &str,
        fallback: &mut Fallback,
        switch: bool,
    ) -> Result<(), String> {
        let mut effort_sent = self.effort_sent;
        let put = self.inner.accepted_model(
            fallback,
            switch,
            &|line| self.say(&line),
            &mut |fallback, switch| {
                if switch {
                    self.client.set_model(child_ref, fallback.model())?;
                }
                let effort = fallback.efforts[fallback.current];
                effort_sent = put_effort(self.client, child_ref, effort, effort_sent)?;
                Ok(())
            },
        );
        self.effort_sent = effort_sent;
        put.map_err(|error| format!("could not set the child model: {error:#}"))
    }

    fn resume(
        &mut self,
        child_ref: &str,
        fallback: &mut Fallback,
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, String> {
        if stopped() {
            return Ok(false);
        }
        (self.gate)()?;
        self.put(child_ref, fallback, true)?;
        if stopped() {
            return Ok(false);
        }
        // The task is in the transcript: ask to go on, never send it again.
        if fallback.accepted {
            self.client
                .send_system_reminder(child_ref, jcode_sdk::turn_retry::CONTINUATION_REMINDER)
        } else {
            self.client
                .send_message(child_ref, self.task, Vec::new(), None)
        }
        .map_err(|error| format!("could not continue the child: {error}"))?;
        Ok(true)
    }

    fn follow(
        &mut self,
        child_ref: &str,
        fallback: &mut Fallback,
        failure: &str,
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, String> {
        let decision = self
            .inner
            .decide(self.client, child_ref, fallback, failure)
            .map_err(|error| format!("{failure}\nfallback failed: {error:#}"))?;
        match decision {
            Decision::GiveUp(report) => return Err(report),
            Decision::Retry { delay, notice } => {
                self.say(&notice);
                if sleep_unless(delay, || stopped().then_some(())).is_some() {
                    return Ok(false);
                }
                // Another request gave up on this model while this one waited.
                // A wait only happens once no other model is left, so one that
                // another request gave up on meanwhile ends this child.
                let model = fallback.model();
                if self.inner.cooldowns.remaining(model).is_some() {
                    return Err(format!(
                        "{model} is resting since another request failed on it, \
                         and no other model is left.\n{failure}"
                    ));
                }
            }
            Decision::Switch { index, notice, .. } => {
                if let Some(notice) = notice {
                    self.say(&notice);
                }
                fallback.current = index;
                fallback.attempts = 0;
            }
        }
        self.resume(child_ref, fallback, stopped)
    }
}

impl ChildFallback for ChildModels<'_> {
    fn start(&mut self, child_ref: &str) -> Result<bool, String> {
        // jcode's default has no name in the config: ask the child for it.
        let switch = self.primary.is_some();
        let primary = if let Some(spec) = self.primary.clone() {
            spec
        } else {
            let Some(model) =
                runtime_model(self.client, child_ref).map_err(|error| format!("{error:#}"))?
            else {
                return Ok(false);
            };
            ModelSpec {
                model,
                effort: None,
            }
        };
        let Some(mut fallback) = Fallback::new(
            "",
            primary,
            Self::list(self.config),
            self.config,
            self.task,
            Arc::from([]),
            false,
        ) else {
            return Ok(false);
        };
        if self.config.models.subagent_fallback.is_some() {
            fallback.list_key = "models.subagent_fallback";
        }
        let resting = self
            .inner
            .skip_resting(&mut fallback)
            .map_err(|error| format!("{error:#}"))?;
        self.put(child_ref, &mut fallback, switch || resting.is_some())?;
        if let Some((resting, left)) = resting {
            self.say(&rest_notice(&resting, left, fallback.model()));
        }
        self.state = Some(fallback);
        Ok(true)
    }

    fn answering(&mut self) {
        let Some(fallback) = &mut self.state else {
            return;
        };
        if let Some(line) = fallback.take_held() {
            let model = fallback.model().to_string();
            self.say(&format!("Now using {model}. {line}"));
        }
    }

    fn switched_to(&self) -> Option<&str> {
        let fallback = self.state.as_ref()?;
        (fallback.current > 0).then(|| fallback.model())
    }

    fn recover(
        &mut self,
        child_ref: &str,
        events: &EventStream,
        failure: &str,
        (acted, accepted): (bool, bool),
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, String> {
        Inner::drain_attempt(
            self.client,
            |wait| events.next_timeout(wait),
            &VecDeque::new(),
        );
        if stopped() {
            return Ok(false);
        }
        let Some(mut fallback) = self.state.take() else {
            return Err(failure.to_string());
        };
        fallback.acted |= acted;
        fallback.accepted |= accepted || acted;
        let followed = self.follow(child_ref, &mut fallback, failure, stopped);
        self.state = Some(fallback);
        followed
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
