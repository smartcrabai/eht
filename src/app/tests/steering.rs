//! Inputs entered while a turn runs. Every test ends with the same question:
//! did each input end up in exactly one place?

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::*;
use crate::testharness::Race;
use crate::tui::model::{Action, EntryKind, Model};

/// The UI model on a live app and a fake daemon, without the event loop.
pub(super) struct Screen {
    pub(super) model: Model,
    seen: usize,
    sink: Arc<Recorder>,
    pub(super) app: Arc<EhtApp>,
    pub(super) fake: FakeHarness,
    pub(super) workspace: tempfile::TempDir,
}

impl Screen {
    /// A Session with the turn `hold`, which ends only on demand.
    fn holding(fake: FakeHarness) -> Self {
        let mut screen = Self::running(fake, "hold");
        screen.until(|screen| screen.rows().contains("waiting"));
        screen
    }

    pub(super) fn running(fake: FakeHarness, prompt: &str) -> Self {
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        let mut screen = Self::on(app, sink, fake);
        screen.enter(prompt);
        screen
    }

    /// An idle Session.
    pub(super) fn on(app: Arc<EhtApp>, sink: Arc<Recorder>, fake: FakeHarness) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
        app.inner.emit_sessions();
        let mut screen = Self {
            model: Model::new("/w".into(), VisibilitySettings::default()),
            seen: 0,
            sink,
            app,
            fake,
            workspace,
        };
        screen.sync();
        screen
    }

    pub(super) fn sync(&mut self) {
        let events = lock(&self.sink.events)[self.seen..].to_vec();
        self.seen += events.len();
        for (event, payload) in events {
            self.model.apply_event(&event, &payload);
        }
    }

    pub(super) fn until(&mut self, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.sync();
            if done(self) {
                // `done` may have seen what the events are yet to tell.
                self.sync();
                return;
            }
            assert!(Instant::now() < deadline, "still:\n{}", self.rows());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub(super) fn rows(&self) -> String {
        screen_rows(&render_turn(&self.model, 76, 24)).join("\n")
    }

    fn key(&mut self, code: KeyCode) -> Option<Action> {
        self.model.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    pub(super) fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    /// Enter a line and deliver it at once, as a fast worker thread would.
    pub(super) fn enter(&mut self, text: &str) {
        self.type_text(text);
        let action = self.key(KeyCode::Enter).unwrap();
        crate::tui::accept(&self.app, &action);
        crate::tui::execute(&self.app, action).unwrap();
        self.sync();
    }

    /// Press keys and carry out what they ask for.
    pub(super) fn press(&mut self, codes: &[KeyCode]) {
        for code in codes {
            if let Some(action) = self.key(*code) {
                self.act(action);
            }
        }
    }

    pub(super) fn status(&self, status: SessionStatus) -> bool {
        let current = self.model.current();
        current.is_some_and(|session| session.status == status)
    }

    /// Carry out an action on this thread; a failure becomes a notice.
    pub(super) fn act(&mut self, action: Action) {
        crate::tui::accept(&self.app, &action);
        match crate::tui::execute(&self.app, action) {
            Ok(Some((name, reply))) if name == "tui.skills" || name == "tui.loop" => {
                self.model.apply_event(&name, &reply);
            }
            Ok(_) => {}
            Err(error) => self.model.notice = Some(error.to_string()),
        }
        self.sync();
    }

    pub(super) fn escape(&mut self) {
        let action = self.key(KeyCode::Esc).unwrap();
        crate::tui::execute(&self.app, action).unwrap();
        self.sync();
    }

    pub(super) fn idle(&self) -> bool {
        self.model
            .current()
            .is_some_and(|session| session.status == SessionStatus::Idle)
            && lock(&self.app.inner.runs).is_empty()
    }

    pub(super) fn delivered(&self) -> Vec<String> {
        lock(&self.fake.state).delivered.clone()
    }

    /// Soft interrupts that wait in the daemon.
    pub(super) fn held(&self) -> Vec<String> {
        let state = lock(&self.fake.state);
        state.held.iter().map(|(_, text)| text.clone()).collect()
    }

    /// Accepted inputs that wait in the app.
    pub(super) fn app_inputs(&self) -> Vec<String> {
        let inputs = lock(&self.app.inner.inputs);
        inputs.values().flat_map(InputQueue::texts).collect()
    }

    pub(super) fn prompts(&self) -> Vec<String> {
        let transcript = self.model.transcript("sdk-session").iter();
        transcript
            .filter(|entry| entry.kind == EntryKind::Prompt)
            .map(|entry| entry.text.clone())
            .collect()
    }

    /// Nothing is in flight: the model got `delivered`, the transcript says
    /// the same, and the composer holds `draft`.
    fn assert_settled(&self, delivered: &[&str], draft: &str) {
        assert_eq!(self.delivered().join("\n\n"), delivered.join("\n\n"));
        assert_eq!(self.prompts().join("\n\n"), delivered.join("\n\n"));
        assert_eq!(self.model.input.text(), draft);
        assert_eq!(self.model.pending().count(), 0, "{}", self.rows());
        assert!(lock(&self.fake.state).held.is_empty(), "left in the daemon");
        assert!(
            lock(&self.app.inner.inputs)
                .values_mut()
                .all(|queue| queue.take_all().is_empty())
        );
    }
}

#[test]
fn text_entered_during_a_turn_is_queued_and_then_delivered() {
    let mut screen = Screen::holding(FakeHarness::start());
    screen.enter("also check the docs");
    assert!(
        screen
            .rows()
            .contains("↳ queued for next step: also check the docs")
    );
    assert!(!screen.rows().contains("› also check the docs"));
    assert_eq!(lock(&screen.fake.state).held.len(), 1);

    screen.fake.inject();
    screen.until(|screen| screen.rows().contains("noted"));
    let rows = screen.rows();
    assert!(!rows.contains("queued"), "{rows}");
    let place = |text: &str| rows.find(text).unwrap_or_else(|| panic!("{text}: {rows}"));
    assert!(place("waiting") < place("› also check the docs"));
    assert!(place("› also check the docs") < place("noted"));

    screen.fake.finish();
    screen.until(Screen::idle);
    screen.assert_settled(&["hold", "also check the docs"], "");
}

#[test]
fn without_the_capability_inputs_wait_and_become_the_next_turn() {
    let mut screen = Screen::holding(FakeHarness::start_without_steering());
    screen.enter("one");
    screen.enter("two");
    assert!(screen.rows().contains("↳ queued for next step: one"));
    assert!(screen.rows().contains("↳ queued for next step: two"));
    assert_eq!(screen.delivered(), ["hold"]);
    screen.fake.finish();
    screen.until(|screen| screen.idle() && screen.delivered().len() == 2);
    screen.assert_settled(&["hold", "one", "two"], "");
}

#[test]
fn a_refused_interrupt_waits_for_the_next_turn() {
    let mut screen = Screen::holding(FakeHarness::start());
    lock(&screen.fake.state).race = Some(Race::RefuseInterrupt);
    screen.enter("one");
    screen.fake.finish();
    screen.until(|screen| screen.idle() && screen.delivered().len() == 2);
    screen.assert_settled(&["hold", "one"], "");
}

#[test]
fn inputs_the_turn_did_not_take_become_the_next_turn() {
    let mut screen = Screen::holding(FakeHarness::start());
    screen.enter("one");
    screen.enter("two");
    screen.fake.finish();
    screen.until(|screen| screen.idle() && screen.delivered().len() == 2);
    screen.assert_settled(&["hold", "one", "two"], "");
}

#[test]
fn escape_returns_undelivered_inputs_in_order_before_the_draft() {
    for steering in [true, false] {
        let mut screen = Screen::holding(if steering {
            FakeHarness::start()
        } else {
            FakeHarness::start_without_steering()
        });
        screen.enter("one");
        screen.enter("two");
        screen.type_text("draft");
        screen.escape();
        screen.until(Screen::idle);
        screen.assert_settled(&["hold"], "one\ntwo\ndraft");
        assert_eq!(lock(&screen.fake.state).cancel_count, 1);
        // Returned text is ordinary text: sending it works.
        screen.enter("!");
        screen.until(|screen| screen.idle() && screen.delivered().len() == 2);
        screen.assert_settled(&["hold", "one\ntwo\ndraft!"], "");
    }
}

#[test]
fn an_input_injected_while_escape_takes_it_back_is_delivered() {
    let mut screen = Screen::holding(FakeHarness::start());
    screen.enter("one");
    screen.enter("two");
    screen.type_text("draft");
    lock(&screen.fake.state).race = Some(Race::InjectBeforeTakeBack);
    screen.escape();
    screen.until(Screen::idle);
    screen.assert_settled(&["hold", "one", "two"], "draft");
}

#[test]
fn an_input_sent_as_the_turn_ends_starts_a_turn_that_is_followed() {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app = Arc::new(EhtApp::new_for_tests_with_client(
        Arc::clone(&sink) as Arc<dyn EventSink>,
        fake.client(),
    ));
    let mut screen = Screen::on(app, sink, fake);
    let session = screen.model.current().unwrap();
    screen.app.select_output(1, Some(&session.id));
    screen.enter("hold");
    screen.until(|screen| screen.rows().contains("waiting"));

    lock(&screen.fake.state).race = Some(Race::FinishBeforeInterrupt);
    screen.enter("one");
    screen.until(|screen| screen.idle() && screen.rows().contains("late reply"));
    screen.assert_settled(&["hold", "one"], "");

    let replies = screen.sink.payloads("output.commit");
    assert_eq!(
        replies
            .iter()
            .map(|reply| reply["text"].as_str())
            .collect::<Vec<_>>(),
        [Some("waiting"), Some("late reply")]
    );
    assert_eq!(replies[0]["turn"], replies[1]["turn"]);
    assert_eq!(replies[0]["part"], 0);
    assert_eq!(replies[1]["part"], 1);
}

#[test]
fn a_lost_connection_returns_the_inputs() {
    let mut screen = Screen::holding(FakeHarness::start());
    screen.enter("one");
    screen.enter("two");
    screen.fake.hang_up();
    screen.until(|screen| screen.model.input == "one\ntwo");
    assert_eq!(screen.prompts(), ["hold"]);
    assert_eq!(screen.model.pending().count(), 0);
}

#[test]
fn a_turn_that_cannot_start_returns_the_input() {
    let mut screen = Screen::holding(FakeHarness::start());
    screen.fake.finish();
    screen.until(Screen::idle);
    let session = screen.model.current().unwrap().id.clone();
    let sessions = &screen.app.inner.sessions;
    sessions.set_run_options(&session, true, None).unwrap();
    screen.type_text("keep me");
    let action = screen.key(KeyCode::Enter).unwrap();
    crate::tui::accept(&screen.app, &action);
    assert!(crate::tui::execute(&screen.app, action).is_err());
    screen.sync();
    screen.assert_settled(&["hold"], "keep me");
}

#[test]
fn quitting_leaves_nothing_in_the_daemon() {
    let mut screen = Screen::holding(FakeHarness::start());
    screen.enter("one");
    screen.app.shutdown();
    assert_eq!(lock(&screen.fake.state).held, []);
}

/// Entering, injecting, finishing and interrupting at the same time, with a
/// different overlap each round.
#[test]
fn no_interleaving_loses_or_repeats_an_input() {
    for round in 0..40_u64 {
        let mut screen = Screen::holding(FakeHarness::start());
        let mut expected = vec!["hold".to_string()];
        let mut workers = Vec::new();
        for n in 0..6_u64 {
            let text = format!("input-{n}");
            screen.type_text(&text);
            expected.push(text);
            let action = screen.key(KeyCode::Enter).unwrap();
            crate::tui::accept(&screen.app, &action);
            let app = Arc::clone(&screen.app);
            workers.push(std::thread::spawn(move || {
                let _ = crate::tui::execute(&app, action);
            }));
            std::thread::sleep(Duration::from_micros((round * 37 + n * 101) % 900));
            match (round + n) % 5 {
                0 => screen.fake.inject(),
                1 if n > 2 => screen.fake.finish(),
                2 if n > 3 && round % 2 == 0 => {
                    let (app, id) = (
                        Arc::clone(&screen.app),
                        screen.model.current().unwrap().id.clone(),
                    );
                    workers.push(std::thread::spawn(move || {
                        let _ = app.interrupt(&id);
                    }));
                }
                _ => {}
            }
        }
        screen.fake.finish();
        for worker in workers {
            worker.join().unwrap();
        }
        screen.until(|screen| screen.idle() && screen.model.pending().next().is_none());
        let mut places: Vec<String> = screen
            .delivered()
            .iter()
            .flat_map(|text| text.split("\n\n"))
            .map(str::to_string)
            .collect();
        assert_eq!(
            places.join("\n"),
            screen.prompts().join("\n"),
            "round {round}: the transcript differs from what the model got"
        );
        places.extend(screen.model.input.text().lines().map(str::to_string));
        places.sort();
        expected.sort();
        assert_eq!(places, expected, "round {round}");
        assert!(lock(&screen.fake.state).held.is_empty(), "round {round}");
    }
}
