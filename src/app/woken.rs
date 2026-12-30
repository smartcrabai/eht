//! Turns that the jcode daemon starts by itself, when a background task or the
//! like wakes a Session (ADR-0035).
//!
//! The daemon starts such a turn only while a client is attached. So, while a
//! background task may still wake the Session, the connection of a turn that
//! ended well stays open and a thread reads its events. A turn the daemon
//! starts runs as any other turn of EHT. An attached client also owns the
//! Session's tools, so the connection closes as soon as nothing is pending.

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use jcode_sdk::JcodeClient;
use jcode_sdk::api::ApiEvent;
use serde_json::json;

use super::{ActiveRun, Inner, PumpMode, RunControl, build_tools, lock};
use crate::config::{Config, DefaultMode};
use crate::types::SessionStatus;

mod pending;

use self::pending::Watch;
pub(super) use self::pending::task_dir;

/// How often the listener looks whether anything is still pending.
const CHECK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });

/// What a second EHT reads instead of the daemon's refusal.
const HELD_ELSEWHERE: &str = "another eht window is waiting for a background task in this \
                              session: close it, or send again when the task is done";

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
    /// Locked for as long as this is attached, to tell a second EHT why the
    /// daemon refuses it.
    waiting: Option<Arc<File>>,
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

    /// Stay attached after a turn that ended well, if jcode may still wake the
    /// Session, unless a turn the daemon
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
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        // A wake that is on its way already is older than a moment.
        let not_before = SystemTime::now() - Duration::from_millis(500);
        let not_before = control
            .woken_at
            .get()
            .map_or(not_before, |woken| not_before.max(*woken));
        let watch = Watch::scan(&lock(&self.task_dir), native_ref, not_before);
        if !watch.pending() && !feed.backlog.iter().any(is_turn_activity) {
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
            waiting: control.waiting.get().cloned().or_else(|| {
                self.lock_waiting(&session.workspace.path, native_ref)
                    .map(Arc::new)
            }),
        };
        let inner = Arc::clone(self);
        let listened = session_id.to_string();
        let spawned = std::thread::Builder::new()
            .name("eht-jcode-idle".to_string())
            .spawn(move || inner.listen(&listened, id, feed, &watch));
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

    fn waiting_file(&self, workspace: &Path, native_ref: &str) -> PathBuf {
        let name = native_ref.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        self.state_dir(workspace).join("waiting").join(name)
    }

    fn lock_waiting(&self, workspace: &Path, native_ref: &str) -> Option<File> {
        let path = self.waiting_file(workspace, native_ref);
        std::fs::create_dir_all(path.parent()?).ok()?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .ok()?;
        file.try_lock().ok()?;
        Some(file)
    }

    /// The daemon's refusal in words, when another EHT holds the Session while
    /// it waits for jcode.
    pub(super) fn explain_refusal(
        &self,
        workspace: &Path,
        native_ref: &str,
        error: anyhow::Error,
    ) -> anyhow::Error {
        let held = format!("{error:#}").contains("owned by another client")
            && File::open(self.waiting_file(workspace, native_ref)).is_ok_and(|file| {
                matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
            });
        if held {
            anyhow::anyhow!(HELD_ELSEWHERE)
        } else {
            error
        }
    }

    /// Wait between two turns until the daemon starts one, a turn of EHT takes
    /// the connection, it closes, or nothing is pending any more.
    fn listen(self: Arc<Self>, session_id: &str, id: u64, mut feed: Feed, watch: &Watch) {
        loop {
            let message = feed.receive.recv_timeout(CHECK);
            if feed.backlog.is_empty()
                && matches!(&message, Ok(Message::Event(event)) if !is_turn_activity(event))
                || matches!(message, Err(RecvTimeoutError::Timeout))
            {
                // Not ours any more: a turn of EHT is about to ask for the feed.
                if !watch.pending() && feed.backlog.is_empty() && self.release(session_id, id) {
                    return;
                }
                continue;
            }
            match message {
                Ok(Message::Event(event)) => {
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
                    if let Some(slot) = self.remove_slot(session_id, id) {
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

    /// Drop the slot `id` of the Session, if it is still the attached one.
    fn remove_slot(&self, session_id: &str, id: u64) -> Option<Attached> {
        let mut attached = lock(&self.attached);
        let ours = attached.get(session_id).is_some_and(|slot| slot.id == id);
        ours.then(|| attached.remove(session_id)).flatten()
    }

    /// Close the connection of slot `id`: nothing is pending.
    fn release(&self, session_id: &str, id: u64) -> bool {
        self.remove_slot(session_id, id).is_some()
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
        let control = Arc::new(RunControl {
            output_generation: self.output_generation(session_id),
            ..RunControl::default()
        });
        control.planning.store(planned, Ordering::Relaxed);
        control.install(client.clone(), native_ref.clone());
        control.adopt();
        let _ = control.woken_at.set(SystemTime::now());
        if let Some(waiting) = lock(&self.attached)
            .get(session_id)
            .and_then(|slot| slot.waiting.clone())
        {
            let _ = control.waiting.set(waiting);
        }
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
            PumpMode::RetireRun,
        );
        self.after_pump(session_id, control.of_loop);
        // Lets go of the waiting lock, unless the Session stays attached, before
        // the next turn can ask for it.
        drop(control);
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
