//! One read-only output pane per TUI process (e16941).

mod page;
mod rex;

use std::collections::HashSet;
use std::io::{self, IsTerminal as _};
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::app::EhtApp;
use crate::domain::visibility::apply_visibility;
use crate::event::MAX_TEXT_BYTES;
use crate::types::{VisibilityCategory, VisibilityMode, VisibilitySettings};
use serde::Deserialize;
use serde_json::Value;

use super::model::Model;

const FALLBACK: &str = "Output browser unavailable; responses remain in the terminal";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Ready,
    Opening { placed: bool },
    Live,
    Draining,
    Off,
}

#[derive(Clone, Copy)]
enum Notice {
    Placed,
    Ended,
    Opened,
    Disconnected,
    QuestionPlaced,
    QuestionUncertain,
    OutputUncertain,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    session_ref: String,
    generation: u64,
    turn: u64,
    part: u64,
    text: String,
}

type ReplyOrder = (u64, u64);

struct State {
    phase: Phase,
    generation: u64,
    latest: Option<(ReplyOrder, String)>,
    painted: Option<(ReplyOrder, VisibilityMode, u32)>,
    question_split: bool,
}

impl State {
    fn new(eligible: bool) -> Self {
        Self {
            phase: if eligible { Phase::Ready } else { Phase::Off },
            generation: 0,
            latest: None,
            painted: None,
            question_split: false,
        }
    }

    fn switch(&mut self) {
        self.generation += 1;
        self.latest = None;
        self.painted = None;
    }

    fn commit(&mut self, current_ref: Option<&str>, mut reply: Reply) {
        let order = (reply.turn, reply.part);
        if !matches!(self.phase, Phase::Off | Phase::Draining)
            && reply.generation == self.generation
            && current_ref == Some(reply.session_ref.as_str())
            && self
                .latest
                .as_ref()
                .is_none_or(|(accepted, _)| order > *accepted)
        {
            reply
                .text
                .truncate(reply.text.floor_char_boundary(MAX_TEXT_BYTES));
            if !reply.text.trim().is_empty() {
                self.latest = Some((order, reply.text));
            }
        }
    }

    fn begin(&mut self, dock_waiting: bool, hidden: bool) -> bool {
        if self.phase != Phase::Ready
            || hidden
            || dock_waiting
            || self.question_split
            || self.latest.is_none()
        {
            return false;
        }
        self.phase = Phase::Opening { placed: false };
        true
    }

    fn allow_question(&self) -> bool {
        !self.question_split && !matches!(self.phase, Phase::Opening { .. } | Phase::Draining)
    }

    fn notice(&mut self, notice: Notice) {
        self.phase = match (self.phase, notice) {
            (Phase::Opening { .. }, Notice::Opened) => Phase::Live,
            (Phase::Opening { .. }, Notice::Placed) => Phase::Opening { placed: true },
            (Phase::Draining, Notice::Placed)
            | (Phase::Opening { .. } | Phase::Live | Phase::Draining, Notice::Ended)
            | (Phase::Ready | Phase::Live, Notice::QuestionUncertain) => Phase::Off,
            (
                Phase::Opening { .. } | Phase::Live,
                Notice::Disconnected | Notice::OutputUncertain,
            ) => self.revoked(),
            (phase, Notice::QuestionPlaced) => {
                self.question_split = false;
                phase
            }
            (phase, _) => phase,
        };
        if matches!(self.phase, Phase::Draining | Phase::Off) {
            self.latest = None;
            self.painted = None;
        }
    }

    fn revoked(&self) -> Phase {
        if matches!(
            self.phase,
            Phase::Opening { placed: false } | Phase::Draining
        ) {
            Phase::Draining
        } else {
            Phase::Off
        }
    }

    /// `None` keeps the previous page; `Some(None)` erases it immediately.
    #[expect(
        clippy::option_option,
        reason = "no update and clearing the page are different effects"
    )]
    fn paint(
        &mut self,
        dock_waiting: bool,
        settings: VisibilitySettings,
    ) -> Option<Option<(String, usize)>> {
        let mode = settings.user_output;
        if mode == VisibilityMode::Hidden {
            return self.painted.take().map(|_| None);
        }
        if self.phase != Phase::Live || dock_waiting || self.question_split {
            return None;
        }
        let (order, text) = self.latest.as_ref()?;
        let key = (*order, mode, settings.rolling_max_lines);
        if self.painted == Some(key) {
            return None;
        }
        self.painted = Some(key);
        let p = apply_visibility(VisibilityCategory::UserOutput, text, &settings);
        Some(Some((p.text, p.fold_count)))
    }
}

pub(super) struct Output {
    host: Option<rex::Host>,
    state: State,
    selection: Option<String>,
    page: Option<page::Page>,
    launched_questions: HashSet<String>,
    tx: Sender<Notice>,
    rx: Receiver<Notice>,
}

impl Output {
    pub(super) fn new() -> Self {
        let host = (io::stdin().is_terminal() && io::stdout().is_terminal())
            .then(rex::Host::current)
            .flatten();
        let (tx, rx) = channel();
        Self {
            state: State::new(host.is_some()),
            host,
            selection: None,
            page: None,
            launched_questions: HashSet::new(),
            tx,
            rx,
        }
    }

    pub(super) fn managed_questions(&self) -> bool {
        self.host.is_some()
    }

    pub(super) fn sync_selection(&mut self, app: &EhtApp, model: &Model) {
        let selected = model.current().map(|session| session.id.as_str());
        if matches!(self.state.phase, Phase::Off | Phase::Draining)
            || self.selection.as_deref() == selected
        {
            return;
        }
        self.state.switch();
        self.selection = selected.map(str::to_owned);
        if let Some(page) = &mut self.page {
            page.publish(self.state.generation, None);
        }
        app.select_output(self.state.generation, selected);
    }

    pub(super) fn commit(&mut self, model: &Model, payload: Value) {
        if let Ok(reply) = serde_json::from_value(payload) {
            self.state
                .commit(model.current().map(|s| s.native_ref.as_str()), reply);
        }
    }

    pub(super) fn tick(&mut self, app: &EhtApp, model: &Model) -> Option<&'static str> {
        let host = self.host.as_ref()?;
        let before = self.state.phase;
        while let Ok(notice) = self.rx.try_recv() {
            self.state.notice(notice);
        }
        if matches!(self.state.phase, Phase::Draining | Phase::Off) {
            if self.selection.take().is_some() {
                app.select_output(self.state.generation, None);
            }
            self.page = None;
        }
        self.launched_questions
            .retain(|id| model.questions.iter().any(|q| &q.request_id == id));
        if self.state.allow_question()
            && let Some((id, url)) = model.questions.iter().find_map(|q| {
                q.browser_url
                    .as_deref()
                    .filter(|_| {
                        !self.launched_questions.contains(&q.request_id)
                            && app.output_question_pending(Some(&q.request_id))
                    })
                    .map(|url| (&q.request_id, url))
            })
        {
            self.launched_questions.insert(id.clone());
            self.state.question_split = host.split(url.as_ref(), None, &self.tx);
        }
        let waiting = !model.questions.is_empty()
            || (self.state.latest.is_some() && app.output_question_pending(None));
        if self.state.begin(
            waiting,
            model.visibility.user_output == VisibilityMode::Hidden,
        ) {
            if let Ok(page) = page::Page::start(self.tx.clone())
                && host.split(page.handoff().as_os_str(), Some(page.launch()), &self.tx)
            {
                self.page = Some(page);
            } else {
                self.state.notice(Notice::Ended);
                app.select_output(self.state.generation, None);
                self.selection = None;
                return Some(FALLBACK);
            }
        }
        if let Some(page) = &mut self.page
            && let Some(body) = self.state.paint(waiting, model.visibility)
        {
            page.publish(self.state.generation, body);
        }
        (matches!(before, Phase::Opening { .. })
            && matches!(self.state.phase, Phase::Off | Phase::Draining))
        .then_some(FALLBACK)
    }
}

#[cfg(test)]
mod output_pane_tests {
    use super::*;

    fn reply(state: &mut State, generation: u64, turn: u64, text: &str) {
        state.commit(
            Some("s"),
            Reply {
                session_ref: "s".into(),
                generation,
                turn,
                part: 0,
                text: text.into(),
            },
        );
    }

    #[test]
    fn first_visible_commit_splits_once_and_requires_placement_and_subscription() {
        let mut s = State::new(true);
        let settings = VisibilitySettings::default();
        assert!(!s.begin(false, false));
        reply(&mut s, 0, 1, " \n");
        assert!(!s.begin(false, false));
        reply(&mut s, 0, 2, "first");
        assert!(!s.begin(false, true));
        assert!(s.begin(false, false));
        s.notice(Notice::Placed);
        assert_eq!(s.paint(false, settings), None);
        s.notice(Notice::Opened);
        assert_eq!(s.paint(false, settings), Some(Some(("first".into(), 0))));
        reply(&mut s, 0, 3, "second");
        assert_eq!(s.paint(false, settings), Some(Some(("second".into(), 0))));
        assert!(!s.begin(false, false));
        s.notice(Notice::Ended);
        s.switch();
        reply(&mut s, 1, 4, "no reopen");
        assert!(!s.begin(false, false));
        assert_eq!(s.paint(false, settings), None);
    }

    #[test]
    fn questions_keep_the_latest_commit_and_wait_for_split_settlement() {
        let mut s = State::new(true);
        let settings = VisibilitySettings::default();
        reply(&mut s, 0, 1, "first");
        assert!(!s.begin(true, false));
        s.question_split = true;
        assert!(!s.begin(false, false));
        s.notice(Notice::QuestionPlaced);
        assert!(s.begin(false, false));
        assert!(!s.allow_question());
        s.notice(Notice::Placed);
        assert!(!s.allow_question());
        s.notice(Notice::Opened);
        assert!(s.allow_question());
        reply(&mut s, 0, 2, "discarded");
        reply(&mut s, 0, 3, "latest");
        assert_eq!(s.paint(true, settings), None);
        assert_eq!(s.paint(false, settings), Some(Some(("latest".into(), 0))));
    }

    #[test]
    fn selection_switch_and_hidden_erase_even_while_the_dock_waits() {
        let mut s = State::new(true);
        let mut settings = VisibilitySettings::default();
        reply(&mut s, 0, 2, "old");
        assert!(s.begin(false, false));
        s.switch();
        s.notice(Notice::Placed);
        s.notice(Notice::Opened);
        reply(&mut s, 0, 99, "late");
        assert_eq!(s.paint(false, settings), None);
        reply(&mut s, 1, 10, "new");
        reply(&mut s, 1, 9, "older turn");
        s.commit(
            Some("s"),
            Reply {
                session_ref: "other".into(),
                generation: 1,
                turn: 11,
                part: 0,
                text: "other session".into(),
            },
        );
        assert_eq!(s.paint(false, settings), Some(Some(("new".into(), 0))));
        settings.user_output = VisibilityMode::Hidden;
        assert_eq!(s.paint(true, settings), Some(None));
        settings.user_output = VisibilityMode::Rolling;
        settings.rolling_max_lines = 1;
        reply(&mut s, 1, 12, "line one\nline two");
        assert_eq!(s.paint(true, settings), None);
        assert_eq!(s.paint(false, settings), Some(Some(("line one".into(), 1))));
    }

    #[test]
    fn a_second_reply_in_the_same_run_replaces_the_first() {
        let mut s = State::new(true);
        let settings = VisibilitySettings::default();
        reply(&mut s, 0, 7, "daemon");
        assert!(s.begin(false, false));
        s.notice(Notice::Opened);
        assert_eq!(s.paint(false, settings), Some(Some(("daemon".into(), 0))));
        s.commit(
            Some("s"),
            Reply {
                session_ref: "s".into(),
                generation: 0,
                turn: 7,
                part: 1,
                text: "submitted".into(),
            },
        );
        reply(&mut s, 0, 7, "duplicate daemon");
        assert_eq!(
            s.paint(false, settings),
            Some(Some(("submitted".into(), 0)))
        );
    }

    #[test]
    fn oversized_reply_is_clipped_at_a_utf8_boundary() {
        let mut s = State::new(true);
        let prefix = "x".repeat(MAX_TEXT_BYTES - 1);
        reply(&mut s, 0, 1, &format!("{prefix}界"));
        assert!(s.begin(false, false));
        s.notice(Notice::Placed);
        s.notice(Notice::Opened);
        let settings = VisibilitySettings {
            user_output: VisibilityMode::Full,
            ..VisibilitySettings::default()
        };
        assert_eq!(s.paint(false, settings), Some(Some((prefix, 0))));
        s.notice(Notice::Disconnected);
        reply(&mut s, 0, 2, "connection gone");
        assert!(!s.begin(false, false));
    }

    #[test]
    fn timeout_revokes_before_late_placement_and_failed_or_non_tty_never_retry() {
        let mut s = State::new(true);
        reply(&mut s, 0, 1, "first");
        assert!(s.begin(false, false));
        s.notice(Notice::Disconnected);
        s.notice(Notice::Opened);
        assert!(!s.allow_question());
        s.notice(Notice::Placed);
        assert!(s.allow_question());
        assert!(!s.begin(false, false));
        assert_eq!(s.paint(false, VisibilitySettings::default()), None);
        let mut failed = State::new(true);
        reply(&mut failed, 0, 1, "first");
        assert!(failed.begin(false, false));
        failed.notice(Notice::Ended);
        assert!(!failed.begin(false, false));
        let mut off = State::new(false);
        reply(&mut off, 0, 1, "ignored");
        assert!(!off.begin(false, false));
    }
}
