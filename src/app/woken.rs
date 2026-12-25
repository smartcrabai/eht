//! Turns that the jcode daemon starts by itself, when a background task or the
//! like wakes a Session (ADR-0035).
//!
//! The daemon starts such a turn only while a client is attached. So the
//! connection of a turn that ended well stays open, and a thread blocks on its
//! events. A turn it starts runs as any other turn of EHT.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::Result;
use jcode_sdk::JcodeClient;
use jcode_sdk::api::ApiEvent;
use serde_json::json;

use super::{ActiveRun, Inner, RunControl, build_tools, lock};
use crate::config::{Config, DefaultMode};
use crate::types::SessionStatus;

/// How long a turn that replaces a connection waits for the daemon to let go of
/// the old one.
const OWNER_WAIT: Duration = Duration::from_secs(2);

/// What arrives on the channel of one attached session.
enum Message {
    Event(Box<ApiEvent>),
    /// The connection is gone.
    Closed,
    /// A turn of EHT takes the connection over.
    Yield(Sender<Feed>),
}

/// The events of one attached session. There is one reader at a time: the turn
/// under way, or the thread that listens between turns.
pub(super) struct Feed {
    send: Sender<Message>,
    receive: Receiver<Message>,
    /// Read while a turn of EHT claimed the Session, for that turn to show.
    pub(super) backlog: VecDeque<ApiEvent>,
}

impl Feed {
    /// Subscribe to `native_ref` on `client`. The thread that forwards the
    /// events holds no handle of the client, so dropping the last one closes the
    /// connection and ends it.
    pub(super) fn open(client: &JcodeClient, native_ref: &str) -> Result<Self> {
        let events = client.events(Some(native_ref));
        let (send, receive) = channel();
        let forward = send.clone();
        std::thread::Builder::new()
            .name("eht-jcode-events".to_string())
            .spawn(move || {
                for event in events {
                    if forward.send(Message::Event(Box::new(event))).is_err() {
                        return;
                    }
                }
                let _ = forward.send(Message::Closed);
            })?;
        Ok(Self {
            send,
            receive,
            backlog: VecDeque::new(),
        })
    }

    /// The next event; `None` when none came in time or the connection closed.
    pub(super) fn next_timeout(&self, timeout: Duration) -> Option<ApiEvent> {
        match self.receive.recv_timeout(timeout) {
            Ok(Message::Event(event)) => Some(*event),
            // A turn that ended asks for the connection only once this reader
            // stopped reading.
            Ok(Message::Closed | Message::Yield(_))
            | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
        }
    }
}

/// A connection that stays attached to a Session between two turns.
pub(super) struct Attached {
    id: u64,
    pub(super) client: JcodeClient,
    pub(super) native_ref: String,
    /// Whether the daemon has the tools of a turn that may not write.
    pub(super) planning: bool,
    send: Sender<Message>,
}

/// Whether `event` belongs to a turn that runs now. Reports about an input of
/// the user are not: they can trail the turn that took it.
pub(super) fn is_turn_activity(event: &ApiEvent) -> bool {
    match event {
        ApiEvent::ToolStart { .. }
        | ApiEvent::ToolExec { .. }
        | ApiEvent::ToolCall { .. }
        | ApiEvent::PermissionRequest { .. }
        | ApiEvent::ReasoningDelta { .. }
        | ApiEvent::TurnStopped { .. } => true,
        ApiEvent::TextDelta { text, .. } => !text.is_empty(),
        ApiEvent::SoftInterruptInjected { client_ids, .. } => client_ids.is_empty(),
        ApiEvent::ConnectionPhase { phase, .. } => {
            phase == "sending request" || phase == "waiting for response"
        }
        _ => false,
    }
}

impl Inner {
    /// Whether a turn that starts now may not write: Plan Mode, or the planning
    /// of `PlanGoal`. Takes no lock of `runs`.
    fn planning_now(&self, session_id: &str, config: &Config) -> bool {
        let mode = lock(&self.modes).get(session_id).copied();
        lock(&self.plan_modes).get(session_id) == Some(&true)
            || (mode.or(config.modes.default) == Some(DefaultMode::PlanGoal)
                && self.ensure_no_skill_run(session_id).is_ok())
    }

    /// Stay attached after a turn that ended well, unless a turn the daemon
    /// started could then do more than a turn of the user's. Call it with `runs`
    /// locked, in the step that retires the turn.
    pub(super) fn attach_idle(
        self: &Arc<Self>,
        session_id: &str,
        control: &RunControl,
        client: &JcodeClient,
        native_ref: &str,
        config: &Config,
        feed: Feed,
    ) {
        if control.is_cancelled()
            || self.closing.load(Ordering::Relaxed)
            // What a `/loop` started would wake turns outside its budgets.
            || lock(&self.looped).contains(session_id)
            // Only the Session on screen is listened to.
            || lock(&self.current).as_deref() != Some(session_id)
            || client.is_closed()
        {
            return;
        }
        let planning = control.planning.load(Ordering::Relaxed);
        // Held across the check, so that a change of mode cannot slip between.
        let mut attached = lock(&self.attached);
        if !planning && self.planning_now(session_id, config) {
            return;
        }
        let id = self.turn_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let slot = Attached {
            id,
            client: client.clone(),
            native_ref: native_ref.to_string(),
            planning,
            send: feed.send.clone(),
        };
        let inner = Arc::clone(self);
        let session = session_id.to_string();
        let spawned = std::thread::Builder::new()
            .name("eht-jcode-idle".to_string())
            .spawn(move || inner.listen(&session, id, feed));
        match spawned {
            Ok(_) => {
                attached.insert(session_id.to_string(), slot);
            }
            Err(error) => tracing::warn!(%error, "could not listen for turns that jcode starts"),
        }
    }

    /// Take the connection of the Session over for a turn of EHT.
    pub(super) fn take_attached(&self, session_id: &str) -> Option<(Attached, Feed)> {
        let slot = lock(&self.attached).remove(session_id)?;
        let (reply, feed) = channel();
        slot.send.send(Message::Yield(reply)).ok()?;
        let feed = feed.recv().ok()?;
        (!slot.client.is_closed()).then_some((slot, feed))
    }

    /// Stop listening to every Session but `keep`: its connection closes, so the
    /// daemon starts no turn in it. A turn that already runs goes on.
    pub(super) fn detach_except(&self, keep: Option<&str>) {
        lock(&self.attached).retain(|session_id, _| Some(session_id.as_str()) == keep);
    }

    /// Stop listening to one Session.
    pub(super) fn detach(&self, session_id: &str) {
        lock(&self.attached).remove(session_id);
    }

    /// Wait between two turns until the daemon starts one, a turn of EHT takes
    /// the connection, or it closes.
    fn listen(self: Arc<Self>, session_id: &str, id: u64, mut feed: Feed) {
        loop {
            match feed.receive.recv() {
                Ok(Message::Event(event)) => {
                    if feed.backlog.is_empty() && !is_turn_activity(&event) {
                        continue;
                    }
                    let runs = lock(&self.runs);
                    // A turn of EHT claimed the Session and asks for the
                    // connection next.
                    if runs.contains_key(session_id) {
                        drop(runs);
                        feed.backlog.push_back(*event);
                        continue;
                    }
                    feed.backlog.push_back(*event);
                    self.woken_turn(session_id, id, runs, feed);
                    return;
                }
                Ok(Message::Yield(reply)) => {
                    let _ = reply.send(feed);
                    return;
                }
                Ok(Message::Closed) | Err(_) => {
                    let lost = {
                        let mut attached = lock(&self.attached);
                        let ours = attached.get(session_id).is_some_and(|slot| slot.id == id);
                        ours.then(|| attached.remove(session_id)).flatten()
                    };
                    if let Some(slot) = lost {
                        self.emit_woken(
                            &slot.native_ref,
                            "jcode closed the connection: it cannot wake this session before \
                             your next message",
                        );
                    }
                    return;
                }
            }
        }
    }

    /// Run the turn that the daemon started on an idle Session.
    fn woken_turn(
        self: &Arc<Self>,
        session_id: &str,
        id: u64,
        mut runs: std::sync::MutexGuard<'_, std::collections::HashMap<String, ActiveRun>>,
        mut feed: Feed,
    ) {
        let connection = {
            let attached = lock(&self.attached);
            attached
                .get(session_id)
                .filter(|slot| slot.id == id)
                .map(|slot| (slot.client.clone(), slot.native_ref.clone(), slot.planning))
        };
        // Detached meanwhile.
        let Some((client, native_ref, planned)) = connection else {
            return;
        };
        if self.closing.load(Ordering::Relaxed) {
            return;
        }
        // The same checks as before a turn of the user's. The tools are the ones
        // the last turn configured, which must not be looser than today's rules.
        let checked = self.require_session(session_id).and_then(|session| {
            let config = Arc::new(self.load_config(&session.workspace.path)?);
            if !planned && self.planning_now(session_id, &config) {
                anyhow::bail!("the Session is planning now");
            }
            Ok((session, config))
        });
        let (session, config) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                drop(runs);
                self.detach(session_id);
                if let Err(cancel) = client.cancel(&native_ref) {
                    tracing::warn!(%cancel, "could not stop a turn that jcode started");
                }
                self.emit_stream_error(
                    &native_ref,
                    format!("stopped a turn that jcode started: {error:#}"),
                );
                return;
            }
        };
        let turn = self.turn_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let control = Arc::new(RunControl::default());
        control.planning.store(planned, Ordering::Relaxed);
        control.install(client.clone(), native_ref.clone());
        control.adopt();
        runs.insert(
            session_id.to_string(),
            ActiveRun {
                turn,
                control: Arc::clone(&control),
                started_at: Instant::now(),
                config: Arc::clone(&config),
            },
        );
        // The pump below is the reader from here on.
        lock(&self.attached).remove(session_id);
        if let Err(error) = self.set_status(session_id, SessionStatus::Running) {
            tracing::warn!(%error, "could not mark the Session as running");
        }
        drop(runs);
        self.announce_woken(&native_ref);
        self.open_steering(session_id, &control);
        let tools: Arc<[_]> = build_tools(self, session_id, &config).into();
        let early = std::mem::take(&mut feed.backlog);
        self.pump(
            session_id,
            turn,
            &control,
            &client,
            &native_ref,
            &mut Some(feed),
            early,
            &tools,
            &config,
            &session.workspace.path,
            None,
            false,
        );
        self.after_pump(session_id, control.of_loop);
        // What came too late for this turn is the next one.
        if let Err(error) = self.deliver_inputs(session_id) {
            self.emit_stream_error(&native_ref, format!("{error:#}"));
        }
    }

    pub(super) fn announce_woken(&self, native_ref: &str) {
        self.emit_woken(native_ref, "woken by jcode");
    }

    fn emit_woken(&self, native_ref: &str, text: &str) {
        self.sink.emit(
            "tool.woken",
            json!({"sessionRef": native_ref, "text": text}),
        );
    }
}

/// Whether the daemon refused because a turn is under way.
pub(super) fn is_busy_refusal(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("is busy")
}

/// Run `configure` until the daemon has let go of the connection that held the
/// Session's tools before.
pub(super) fn after_the_old_owner<T>(mut configure: impl FnMut() -> Result<T>) -> Result<T> {
    let deadline = Instant::now() + OWNER_WAIT;
    loop {
        match configure() {
            Err(error)
                if format!("{error:#}").contains("owned by another client")
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}
