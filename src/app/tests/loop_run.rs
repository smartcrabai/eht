//! `/loop` (ADR-0031), from the keys to the fake daemon. The tests move the
//! loop's clock themselves; every other part is the real one.

use std::ops::{Deref, DerefMut};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::skill_calls::Skills;
use super::steering::Screen;
use super::*;
use crate::loop_run::Budgets;
use crate::tui::model::{Action, EntryKind, Model};

/// A [`Screen`] whose turns end on demand, and the loop's clock.
pub(super) struct LoopScreen {
    screen: Screen,
    /// How far the loop's clock is ahead.
    ahead: Duration,
}

impl Deref for LoopScreen {
    type Target = Screen;

    fn deref(&self) -> &Screen {
        &self.screen
    }
}

impl DerefMut for LoopScreen {
    fn deref_mut(&mut self) -> &mut Screen {
        &mut self.screen
    }
}

impl LoopScreen {
    /// An idle Session in a workspace with the config `config`.
    pub(super) fn new(config: &str) -> Self {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let app = Arc::new(EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        ));
        Self::on(Screen::on(app, sink, fake), config)
    }

    fn on(screen: Screen, config: &str) -> Self {
        lock(&screen.fake.state).hold_every_turn = true;
        let dir = screen.workspace.path().join(".eht");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.yaml"), config).unwrap();
        Self {
            screen,
            ahead: Duration::ZERO,
        }
    }

    /// Type a line and press Enter; every request is carried out at once.
    pub(super) fn line(&mut self, line: &str) {
        for c in line.chars() {
            self.press(&[KeyCode::Char(c)]);
        }
        self.press(&[KeyCode::Enter]);
        if line.starts_with("/loop 1m ") {
            self.ahead = Duration::ZERO;
        }
    }

    /// One round of the event loop; true when a repetition went out.
    pub(super) fn tick(&mut self, idle_allowed: bool) -> bool {
        self.sync();
        let now = Instant::now() + self.ahead;
        let app = Arc::clone(&self.screen.app);
        let idle = idle_allowed
            && self
                .model
                .loop_session()
                .is_none_or(|session| app.is_idle(session));
        self.sync_children();
        let action = self.model.loop_tick(now, idle);
        self.sync_children();
        let sent = action.is_some();
        if let Some(action) = action {
            if let Some(id) = self.screen.model.loop_input() {
                self.screen.app.expect_repetition(id);
            }
            self.act(action);
        }
        sent
    }

    fn sync_children(&mut self) {
        let (generation, turn) = self.screen.model.loop_ledger_key();
        let (spent, running) = self.screen.app.loop_ledger().sync(generation, turn);
        self.screen.model.loop_children(spent, running);
    }

    /// The interval of one minute is up once more.
    pub(super) fn pass_interval(&mut self) {
        self.ahead += Duration::from_secs(60);
        assert!(!self.tick(false));
    }

    /// Wait for the daemon to have the turn's message.
    pub(super) fn until_running(&mut self) {
        self.until(|screen| {
            screen.status(SessionStatus::Running)
                && screen.model.pending().next().is_none()
                && screen.fake.holds_turn()
        });
    }

    pub(super) fn until_idle(&mut self) {
        let app = Arc::clone(&self.screen.app);
        self.until(|screen| {
            let session = screen.model.current().unwrap();
            !session.is_busy()
                && app.is_idle(&session.id)
                && screen.model.pending().next().is_none()
        });
    }

    pub(super) fn finish_turn(&mut self) {
        self.fake.finish();
        self.until_idle();
    }

    pub(super) fn fail_turn(&mut self) {
        self.fake.fail();
        self.until_idle();
    }

    pub(super) fn ctrl_c(&mut self) {
        // As a first press: the second of two in a row quits.
        self.model.quit_armed = None;
        let key = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let action = self.model.on_key(key).unwrap();
        self.act(action);
    }

    pub(super) fn user_turn(&mut self) {
        self.line("by hand");
        self.until_running();
    }

    pub(super) fn exit(&mut self) {
        if !self.model.quit {
            let key = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
            assert_eq!(self.model.on_key(key), None);
            self.screen.app.shutdown();
        }
        self.tick(false);
    }

    /// Start a loop and send its first repetition.
    fn start(&mut self, line: &str) {
        self.line(line);
        assert!(self.tick(true), "{}", self.rows());
        self.until_running();
    }

    /// End the repetition under way, as the event loop would.
    fn end_repetition(&mut self) {
        self.finish_turn();
        self.model.settle_loop_turn(true);
    }

    fn running(&self) -> bool {
        self.model.looping.active.is_some()
    }

    fn runs(&self) -> u32 {
        self.model.looping.active.as_ref().unwrap().runs
    }

    fn spent(&self) -> u64 {
        self.model.looping.active.as_ref().unwrap().spent
    }

    fn entries(&self) -> String {
        let entries = self.model.transcript("sdk-session");
        entries
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The card that says why the loop ended.
    fn stopped(&self) -> &str {
        let entry =
            self.model.transcript("sdk-session").iter().rfind(|entry| {
                entry.kind == EntryKind::Card && entry.text.starts_with("Loop stopped")
            });
        entry.map_or("", |entry| entry.text.as_str())
    }

    fn messages(&self) -> Vec<String> {
        let state = lock(&self.fake.state);
        state.delivered.clone()
    }
}

#[test]
fn the_first_repetition_goes_at_once_and_the_next_one_after_the_interval() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check the build");
    assert_eq!(screen.messages(), ["check the build"]);
    screen.end_repetition();
    assert!(!screen.tick(true), "the interval is not up");
    screen.ahead = Duration::from_secs(59);
    assert!(!screen.tick(true));
    screen.ahead = Duration::from_secs(60);
    assert!(screen.tick(true));
    assert_eq!(screen.runs(), 2);
}

#[test]
fn repetitions_missed_during_a_turn_become_one() {
    let mut screen = LoopScreen::new("");
    screen.line("/loop 1m check");
    screen.user_turn();
    for _ in 0..5 {
        screen.pass_interval();
        assert!(!screen.tick(true), "no turn starts during the user's");
    }
    screen.finish_turn();
    assert!(screen.tick(true));
    screen.until_running();
    screen.end_repetition();
    assert!(!screen.tick(true), "only one was owed");
    assert_eq!(screen.messages(), ["by hand", "check"]);
}

#[test]
fn no_repetition_starts_while_a_question_or_a_permission_waits() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    screen.fake.ask_question("go on?");
    screen.until(|screen| !screen.model.questions.is_empty());
    screen.pass_interval();
    screen.pass_interval();
    assert!(!screen.tick(true));
    screen.press(&[KeyCode::Enter]);
    screen.fake.ask_permission("permission-1");
    screen.until(|screen| !screen.model.questions.is_empty());
    screen.pass_interval();
    assert!(!screen.tick(true));
    screen.press(&[KeyCode::Char('1')]);
    screen.end_repetition();
    assert!(screen.tick(true));
    assert_eq!(screen.runs(), 2);
}

#[test]
fn no_repetition_starts_during_a_skill_run_or_a_planning_turn() {
    let mut screen = LoopScreen::new("modes:\n  default: plangoal\n");
    screen.line("/loop 1m check");
    let session = screen.model.current().unwrap().id.clone();
    screen.app.start_skill_run(&session, "ship it").unwrap();
    screen.until(|screen| screen.status(SessionStatus::Running));
    screen.pass_interval();
    assert!(!screen.app.is_idle(&session));
    assert!(!screen.tick(true));
    assert_eq!(screen.runs(), 0);

    // A planning turn of the user's.
    let mut screen = LoopScreen::new("modes:\n  default: plangoal\n");
    screen.line("/loop 1m check");
    screen.user_turn();
    assert!(!screen.tick(true));
    assert_eq!(screen.runs(), 0);
}

#[test]
fn the_budgets_default_to_20_runs_2_hours_and_2m_tokens() {
    let budgets = Budgets::from(&crate::config::Config::default().loops);
    assert_eq!(
        budgets,
        Budgets {
            max_runs: 20,
            max_minutes: 120,
            max_tokens: 2_000_000,
        }
    );
}

#[test]
fn the_run_cap_stops_the_loop_after_its_last_repetition() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    for run in 2..=20 {
        screen.end_repetition();
        screen.pass_interval();
        assert!(screen.tick(true), "run {run}");
        screen.until_running();
    }
    assert!(screen.running(), "the last repetition is still under way");
    screen.end_repetition();
    assert!(!screen.running());
    assert_eq!(
        screen.stopped(),
        "Loop stopped: reached the 20-run cap · 20/20 runs · 0/2M tokens"
    );
    screen.pass_interval();
    assert!(!screen.tick(true));
    assert_eq!(screen.messages().len(), 20);
}

#[test]
fn the_time_budget_stops_the_loop() {
    let mut screen = LoopScreen::new("loop:\n  max_minutes: 3\n");
    screen.start("/loop 1m check");
    screen.end_repetition();
    screen.pass_interval();
    screen.pass_interval();
    assert!(screen.running());
    screen.ahead = Duration::from_mins(3);
    assert!(!screen.tick(true));
    assert!(!screen.running());
    assert!(
        screen
            .stopped()
            .starts_with("Loop stopped: ran for the limit of 3m"),
        "{}",
        screen.stopped()
    );
}

#[test]
fn the_token_budget_counts_each_model_call_once() {
    let mut screen = LoopScreen::new("loop:\n  max_tokens: 1000\n");
    screen.start("/loop 1m check");
    // Two snapshots of one call, then, after a tool, another call.
    screen.fake.report_usage(100, 1);
    screen.fake.report_usage(100, 50);
    screen.until(|screen| {
        screen
            .model
            .looping
            .active
            .as_ref()
            .is_some_and(|active| active.spent == 150)
    });
    screen.fake.finish_tool();
    screen.fake.report_usage(100, 50);
    screen.end_repetition();
    assert_eq!(screen.spent(), 300);
    // A turn by hand is not the loop's.
    screen.user_turn();
    screen.fake.report_usage(5000, 5000);
    screen.finish_turn();
    assert_eq!(screen.spent(), 300);
    screen.pass_interval();
    assert!(screen.tick(true));
    screen.until_running();
    screen.fake.report_usage(600, 100);
    screen.end_repetition();
    assert_eq!(
        screen.stopped(),
        "Loop stopped: used up the budget of 1k tokens · 2/20 runs · 1k/1k tokens"
    );
}

/// Child sessions do not count: their events stay with the tool that runs them.
/// A child run on a thread of its own, its turn held by the daemon.
struct Child<T>(std::thread::JoinHandle<T>);

impl LoopScreen {
    /// Go round the event loop until `done`.
    fn tick_until(&mut self, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            assert!(Instant::now() < deadline, "{}", self.rows());
            std::thread::sleep(Duration::from_millis(10));
            assert!(!self.tick(true));
        }
    }

    fn session(&self) -> String {
        self.model.current().unwrap().id.clone()
    }

    /// Run `work` against the app and wait until its child session has a turn.
    fn child<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&Arc<EhtApp>, &str) -> T + Send + 'static,
    ) -> Child<T> {
        lock(&self.fake.state).hold_children = true;
        let (app, session) = (Arc::clone(&self.screen.app), self.session());
        let thread = std::thread::spawn(move || work(&app, &session));
        self.until(|screen| screen.fake.held_children() == 1);
        Child(thread)
    }

    fn subagent(&mut self) -> Child<Result<serde_json::Value, String>> {
        self.child(|app, session| app.inner.run_subagent_task(session, "explore"))
    }

    fn workflow(&mut self) -> Child<Result<serde_json::Value, String>> {
        lock(&self.app.inner.workflow_approved).insert("t".to_string());
        self.child(|app, session| {
            let script = "export const meta = {\"name\":\"t\"}\nreturn await agent('explore');";
            app.inner.run_workflow_tool(session, script, &json!({}))
        })
    }

    /// The child's model call, which jcode reports twice as it grows.
    fn child_call(&self, input: u64, output: u64) {
        self.fake.report_child_usage(input, output / 2);
        self.fake.report_child_usage(input, output);
    }

    fn finish_child<T>(&mut self, child: Child<T>) -> T {
        self.fake.finish_children();
        let result = child.0.join().unwrap();
        // What the event loop does with the ledger on its next round.
        self.tick(false);
        result
    }
}

#[test]
fn the_tokens_of_a_subagent_of_a_repetition_count_once_and_one_of_a_user_turn_does_not() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    let child = screen.subagent();
    screen.child_call(1_000, 200);
    screen.finish_child(child).unwrap();
    assert_eq!(screen.spent(), 1_200);

    screen.end_repetition();
    screen.user_turn();
    screen.tick(false);
    let child = screen.subagent();
    screen.child_call(5_000, 10);
    screen.finish_child(child).unwrap();
    assert_eq!(screen.spent(), 1_200);
}

#[test]
fn a_child_that_uses_up_the_budget_stops_the_loop_when_the_repetition_ends() {
    let mut screen = LoopScreen::new("loop:\n  max_tokens: 1000\n");
    screen.start("/loop 1m check");
    let child = screen.subagent();
    screen.child_call(900, 100);
    screen.finish_child(child).unwrap();
    screen.end_repetition();
    assert_eq!(
        screen.stopped(),
        "Loop stopped: used up the budget of 1k tokens · 1/20 runs · 1k/1k tokens"
    );
}

#[test]
fn the_tokens_of_the_advisor_count() {
    let mut screen = LoopScreen::new("models:\n  advisor: a1\n");
    screen.start("/loop 1m check");
    let workspace = screen.workspace.path().to_path_buf();
    let child = screen.child(move |app, session| {
        app.inner
            .advisor_opinion(session, &workspace, "sdk-session", "a plan", "the plan")
    });
    screen.child_call(300, 40);
    screen.finish_child(child);
    assert_eq!(screen.spent(), 340);
}

#[test]
fn the_tokens_of_every_model_of_a_child_that_falls_back_count() {
    let mut screen = LoopScreen::new("models:\n  subagent: c1\n  subagent_fallback: [c2]\n");
    screen.start("/loop 1m check");
    let child = screen.subagent();
    screen.child_call(1_000, 200);
    screen
        .fake
        .fail_children("status: 404 Not Found: model_not_found");
    screen.until(|screen| screen.fake.held_children() == 1);
    // The same counts as before: another call all the same.
    screen.child_call(1_000, 200);
    screen.finish_child(child).unwrap();
    assert_eq!(screen.spent(), 2_400);
}

#[test]
fn the_tokens_of_a_workflow_agent_count() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    let child = screen.workflow();
    screen.child_call(700, 30);
    screen.finish_child(child).unwrap();
    assert_eq!(screen.spent(), 730);
}

#[test]
fn a_workflow_that_outlives_its_repetition_is_counted_and_holds_the_next_one() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    let child = screen.workflow();
    // The turn settles while the run goes on.
    screen.end_repetition();
    screen.pass_interval();
    assert!(!screen.tick(true));
    screen.line("/loop status");
    assert!(screen.entries().contains("waits for child sessions"));
    screen.child_call(700, 30);
    screen.tick_until(|screen| screen.spent() == 730);
    assert_eq!(screen.runs(), 1);
    screen.finish_child(child).unwrap();
    assert!(screen.tick(true));
    assert_eq!(screen.runs(), 2);
}

#[test]
fn a_child_that_goes_on_past_the_budget_stops_the_loop_and_is_not_killed() {
    let mut screen = LoopScreen::new("loop:\n  max_tokens: 1000\n");
    screen.start("/loop 1m check");
    let child = screen.workflow();
    screen.end_repetition();
    screen.child_call(900, 100);
    screen.tick_until(|screen| !screen.running());
    assert!(screen.stopped().contains("used up the budget of 1k tokens"));
    assert!(
        screen
            .stopped()
            .ends_with("Child sessions that still run are not stopped.")
    );
    assert_eq!(screen.fake.held_children(), 1);
    assert_eq!(lock(&screen.fake.state).cancel_count, 0);
    // What it still uses is reported.
    screen.child_call(2_000, 0);
    screen.finish_child(child).unwrap();
    screen.line("/loop status");
    assert!(screen.entries().contains("3k/1k tokens"));
}

#[test]
fn loop_is_refused_in_plangoal_mode_and_during_a_skill_run() {
    let mut screen = LoopScreen::new("");
    screen.line("/mode plangoal");
    screen.until(|screen| screen.model.current().unwrap().mode.as_deref() == Some("plangoal"));
    screen.line("/loop 1m check");
    assert!(!screen.tick(true));
    assert!(!screen.running());
    assert!(screen.entries().contains("does not run in PlanGoal mode"));

    let mut screen = LoopScreen::new("");
    let skill = json!({"sessionRef": "sdk-session", "phase": "active", "step": 1});
    screen.model.apply_event("skill.state", &skill);
    screen.line("/loop 1m check");
    assert!(!screen.tick(true));
    assert!(!screen.running());
    assert!(
        screen
            .entries()
            .contains("does not start during a skill run")
    );
}

#[test]
fn a_repetition_is_held_while_the_session_is_in_plangoal_mode() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    screen.end_repetition();
    screen.line("/mode plangoal");
    screen.until(|screen| screen.model.current().unwrap().mode.as_deref() == Some("plangoal"));
    screen.pass_interval();
    assert!(!screen.tick(true));
    screen.line("/mode interactive");
    screen.until(|screen| screen.model.current().unwrap().mode.as_deref() == Some("interactive"));
    assert!(screen.tick(true));
}

#[test]
fn a_failed_repetition_stops_the_loop_and_a_failed_turn_by_hand_does_not() {
    let mut screen = LoopScreen::new("");
    screen.line("/loop 1m check");
    screen.user_turn();
    screen.fail_turn();
    screen.model.settle_loop_turn(true);
    assert!(screen.running());
    assert!(screen.tick(true));
    screen.until_running();
    screen.fail_turn();
    screen.model.settle_loop_turn(true);
    assert!(!screen.running());
    assert!(screen.stopped().contains("its turn failed"));
}

#[test]
fn esc_and_ctrl_c_stop_the_loop_only_during_its_own_turn() {
    for cut in [LoopScreen::ctrl_c, |screen: &mut LoopScreen| {
        screen.escape();
    }] {
        let mut screen = LoopScreen::new("");
        screen.line("/loop 1m check");
        screen.user_turn();
        cut(&mut screen);
        screen.until_idle();
        assert!(screen.running(), "the user's own turn was interrupted");
        assert!(screen.tick(true));
        screen.until_running();
        cut(&mut screen);
        assert!(!screen.running());
        assert!(screen.stopped().contains("interrupted"));
        screen.until_idle();
        assert_eq!(screen.model.input, "");
    }
}

#[test]
fn loop_stop_lets_the_turn_go_on() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    screen.line("/loop stop");
    assert!(!screen.running());
    assert!(screen.status(SessionStatus::Running));
    assert!(screen.stopped().contains("/loop stop"));
    // Said once, and not as a diagnostic of the typed command.
    let entries = screen.model.transcript("sdk-session");
    let said = entries.iter().filter(|e| e.text.contains("Loop stopped"));
    assert_eq!(said.count(), 1);
    screen.end_repetition();
    screen.pass_interval();
    assert!(!screen.tick(true));
    screen.line("/loop stop");
    assert!(screen.entries().contains("No loop is running"));
}

#[test]
fn new_open_and_quit_end_the_loop() {
    for (line, reason) in [("/new", "/new"), ("/open /tmp", "/open")] {
        let mut screen = LoopScreen::new("");
        screen.start("/loop 1m check");
        for c in line.chars() {
            screen.press(&[KeyCode::Char(c)]);
        }
        // The command itself is not carried out: its end of the loop is at once.
        screen.model.on_key(KeyEvent::from(KeyCode::Enter));
        assert!(!screen.running(), "{line}");
        assert!(screen.stopped().contains(reason), "{}", screen.stopped());
        assert!(!screen.model.looping.turn_running());
    }
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    screen.exit();
    assert!(!screen.running());
}

/// Nothing of a loop is written down, so a new UI on the same app, which is
/// what a restart, `--continue` and `--resume` give, has none.
#[test]
fn a_loop_is_not_persisted() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m remember-this-instruction");
    screen.end_repetition();
    let state = screen.app.inner.state_dir(screen.workspace.path());
    for entry in walk(&state) {
        let bytes = std::fs::read(&entry).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("remember-this-instruction"), "{entry:?}");
    }
    let mut model = Model::new("/w".into(), VisibilitySettings::default());
    model.apply_event(
        "sessions",
        &json!({"sessions": screen.model.sessions.clone()}),
    );
    assert_eq!(model.loop_status(), None);
    assert_eq!(model.loop_tick(Instant::now(), true), None);
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flat_map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

#[test]
fn one_loop_at_a_time_and_bad_commands_say_why() {
    let mut screen = LoopScreen::new("");
    for (line, said) in [
        ("/loop 30s check", "Bad interval 30s"),
        ("/loop 5m /new", "/new is not a skill"),
        ("/loop 5m /loop 1m x", "/loop is not a skill"),
        (
            "/loop 5m /usr/bin/true",
            "Unknown command in the instruction",
        ),
        ("/loop 5m /missing", "/missing is not a skill"),
        ("/loop 5m", "Usage: /loop"),
    ] {
        screen.line(line);
        assert!(!screen.running(), "{line}");
        assert!(
            screen.entries().contains(said),
            "{line}: {}",
            screen.entries()
        );
    }
    screen.line("/loop 5m first");
    screen.line("/loop 5m second");
    assert!(screen.entries().contains("A loop is already running"));
    assert!(screen.tick(true));
    screen.until_running();
    assert_eq!(screen.messages(), ["first"]);
}

#[test]
fn zero_budgets_and_an_unreadable_config_start_no_loop() {
    for (config, said) in [
        ("loop:\n  max_runs: 0\n", "must be at least 1"),
        ("loop:\n  max_run: 3\n", "unknown field"),
    ] {
        let mut screen = LoopScreen::new(config);
        screen.line("/loop 1m check");
        assert!(!screen.running());
        assert!(screen.entries().contains(said), "{}", screen.entries());
    }
}

#[test]
fn a_folder_that_raises_a_budget_is_asked_about_first() {
    let mut screen = LoopScreen::new("loop:\n  max_runs: 21\n");
    screen.line("/loop 1m check");
    assert!(!screen.running());
    assert!(
        screen.entries().contains("The loop did not start"),
        "{}",
        screen.entries()
    );
}

#[test]
fn the_status_line_and_loop_status_show_runs_next_time_and_tokens() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 2h check");
    screen.fake.report_usage(12_000, 345);
    screen.until(|screen| screen.rows().contains("12.3k/2M"));
    let status = screen.model.loop_status().unwrap();
    let time = status
        .strip_prefix("loop 1/20 · next ")
        .and_then(|rest| rest.strip_suffix(" · 12.3k/2M"))
        .unwrap();
    assert!(
        chrono::NaiveTime::parse_from_str(time, "%H:%M").is_ok(),
        "{time}"
    );
    assert!(screen.rows().contains(&status), "{}", screen.rows());
    let narrow = screen_rows(&render_turn(&screen.model, 50, 24)).join("\n");
    assert!(narrow.contains(&status), "{narrow}");
    screen.line("/loop status");
    let shown = screen.entries();
    assert!(shown.contains("Loop every 2h: check"), "{shown}");
    assert!(
        shown.contains("Runs 1/20 · tokens 12.3k/2M · time 0m/2h"),
        "{shown}"
    );
}

#[test]
fn completion_and_help_offer_loop() {
    let mut screen = LoopScreen::new("");
    screen.press(&[KeyCode::Char('/'), KeyCode::Char('l'), KeyCode::Char('o')]);
    assert!(
        screen
            .model
            .suggestions()
            .iter()
            .any(|suggestion| suggestion.word == "loop")
    );
    screen.model.input.clear();
    screen.line("/help");
    assert!(screen.entries().contains("/loop <Nm|Nh> <instruction>"));
}

#[test]
fn a_skill_is_called_on_every_repetition() {
    let skills = Skills::new();
    skills.list("tidy", "d", "Tidy up.");
    // `Skills` answers at once; the loop's test wants turns that end on demand.
    let (screen, _files) = skills.into_screen();
    let mut screen = LoopScreen::on(screen, "");
    screen.start("/loop 1m /tidy the docs");
    screen.end_repetition();
    screen.pass_interval();
    assert!(screen.tick(true));
    screen.until_running();
    screen.end_repetition();
    assert_eq!(screen.messages(), ["/tidy the docs", "/tidy the docs"]);
    let reminders = lock(&screen.fake.state).reminders.clone();
    assert_eq!(reminders.len(), 2);
    for reminder in reminders {
        assert!(reminder.unwrap().contains("Tidy up."));
    }
    assert!(screen.running());
}

#[test]
fn a_skill_that_is_gone_stops_the_loop_and_leaves_the_composer_alone() {
    let skills = Skills::new();
    skills.list("gone", "d", "body");
    let (screen, files) = skills.into_screen();
    let mut screen = LoopScreen::on(screen, "");
    screen.line("/loop 1m /gone");
    lock(&screen.fake.state).skills.clear();
    drop(files);
    screen.tick(true);
    screen.until(|screen| screen.model.pending().next().is_none());
    screen.until_idle();
    screen.model.settle_loop_turn(true);
    assert!(!screen.running());
    assert!(screen.stopped().contains("its turn failed"));
    assert_eq!(screen.model.input, "");
    assert_eq!(screen.messages(), [] as [String; 0]);
}

#[test]
fn a_repetition_does_not_move_a_scrolled_transcript() {
    let mut screen = LoopScreen::new("");
    screen.line("/loop 1m check");
    screen.model.scroll = Some(3);
    assert!(screen.tick(true));
    assert_eq!(screen.model.scroll, Some(3));
}

/// `/loop` comes from typed input only: the model has no tool for it, and no
/// session gets jcode's `schedule`, which would repeat without a budget.
#[test]
fn the_model_can_neither_loop_nor_schedule() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    let blocked = |screen: &LoopScreen| {
        let state = lock(&screen.fake.state);
        let config = state.configuration.clone().unwrap();
        assert_eq!(config.disabled, ["schedule", "swarm"]);
        assert!(config.custom.iter().all(|tool| !tool.name.contains("loop")));
    };
    blocked(&screen);
    assert!(
        !lock(&screen.fake.state)
            .effective_tools
            .contains(&"schedule".to_string())
    );
    // A child session is configured too, before it gets its task.
    lock(&screen.fake.state).hold_every_turn = false;
    let session = screen.model.current().unwrap().id.clone();
    screen
        .app
        .inner
        .run_subagent_task(&session, "child task")
        .unwrap();
    blocked(&screen);
    assert_eq!(
        lock(&screen.fake.state).messages.last().unwrap().2,
        ["schedule", "swarm"]
    );
}

/// The `Send` of a repetition is the one typed input makes.
#[test]
fn a_repetition_is_sent_like_typed_input() {
    let mut screen = LoopScreen::new("");
    screen.line("/loop 1m check");
    let action = screen.model.loop_tick(Instant::now(), true);
    assert!(
        matches!(action, Some(Action::Send { ref text, .. }) if text == "check"),
        "{action:?}"
    );
}

impl LoopScreen {
    /// The tools disabled when each message was sent.
    fn sent(&self) -> Vec<(String, Vec<String>)> {
        lock(&self.fake.state)
            .messages
            .iter()
            .map(|(_, content, disabled)| (content.clone(), disabled.clone()))
            .collect()
    }

    fn has_tool(&self, name: &str) -> bool {
        lock(&self.fake.state)
            .effective_tools
            .iter()
            .any(|tool| tool == name)
    }
}

fn disabled(content: &str, tools: &[&str]) -> (String, Vec<String>) {
    let tools = tools.iter().map(ToString::to_string).collect();
    (content.to_string(), tools)
}

const TYPED: &[&str] = &["schedule"];
const LOOPED: &[&str] = &["schedule", "swarm"];

#[test]
fn a_repetition_runs_without_swarm_and_the_next_typed_turn_gets_it_back() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    assert!(!screen.has_tool("swarm"));
    screen.end_repetition();
    screen.user_turn();
    assert!(screen.has_tool("swarm"));
    screen.finish_turn();
    screen.pass_interval();
    assert!(screen.tick(true));
    screen.until_running();
    assert!(!screen.has_tool("swarm"));
    assert_eq!(
        screen.sent(),
        [
            disabled("check", LOOPED),
            disabled("by hand", TYPED),
            disabled("check", LOOPED),
        ]
    );
}

#[test]
fn an_input_steered_into_a_repetition_shares_its_tools_and_one_left_over_does_not() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    screen.line("joins");
    screen.until(|screen| !lock(&screen.fake.state).held.is_empty());
    screen.fake.inject();
    screen.until(|screen| screen.model.pending().next().is_none());
    // Held by the daemon and never injected: it goes out as a typed turn.
    screen.line("left over");
    screen.until(|screen| !lock(&screen.fake.state).held.is_empty());
    screen.fake.finish();
    screen.until(|screen| lock(&screen.fake.state).messages.len() == 2 && screen.fake.holds_turn());
    assert!(screen.has_tool("swarm"));
    assert_eq!(
        screen.sent(),
        [disabled("check", LOOPED), disabled("left over", TYPED)]
    );
}

#[test]
fn a_repetition_is_never_steered_into_a_typed_turn() {
    let mut screen = LoopScreen::new("");
    screen.user_turn();
    // As when a typed turn starts just before the repetition arrives.
    let session = screen.session();
    screen.app.expect_repetition("r1");
    screen
        .app
        .accept_input(&session, "r1".into(), "check".into());
    screen.app.deliver_inputs(&session).unwrap();
    assert_eq!(lock(&screen.fake.state).held.len(), 0);
    screen.fake.finish();
    screen.until(|screen| lock(&screen.fake.state).messages.len() == 2);
    assert_eq!(
        screen.sent(),
        [disabled("by hand", TYPED), disabled("check", LOOPED)]
    );
}

#[test]
fn a_repetition_is_not_sent_while_jcode_still_lists_swarm() {
    let mut screen = LoopScreen::new("");
    lock(&screen.fake.state).kept_tool = Some("swarm".to_string());
    screen.line("/loop 1m check");
    assert!(screen.tick(true));
    screen.until_idle();
    screen.tick(true);
    assert!(!screen.running());
    assert!(
        screen
            .entries()
            .contains("left the blocked tool swarm enabled")
    );
    assert!(screen.stopped().contains("its turn failed"));
    assert_eq!(screen.sent(), []);
    // A typed turn may have it.
    screen.user_turn();
    assert_eq!(screen.sent(), [disabled("by hand", TYPED)]);
}

#[test]
fn a_repetition_that_falls_back_still_runs_without_swarm() {
    let mut screen = LoopScreen::new("models:\n  fallback: [second]\n");
    screen.start("/loop 1m check");
    screen
        .fake
        .fail_with("status: 404 Not Found: model_not_found");
    screen.until(|screen| lock(&screen.fake.state).messages.len() == 2 && screen.fake.holds_turn());
    let tools: Vec<_> = screen.sent().into_iter().map(|(_, tools)| tools).collect();
    assert_eq!(tools, [LOOPED, LOOPED]);
}

#[test]
fn only_the_child_sessions_of_a_repetition_lose_swarm() {
    let mut screen = LoopScreen::new("");
    screen.start("/loop 1m check");
    let child = screen.subagent();
    screen.finish_child(child).unwrap();
    screen.end_repetition();
    screen.user_turn();
    screen.tick(false);
    let child = screen.subagent();
    screen.finish_child(child).unwrap();
    let children: Vec<_> = screen
        .sent()
        .into_iter()
        .filter(|(content, _)| content == "explore")
        .collect();
    assert_eq!(
        children,
        [disabled("explore", LOOPED), disabled("explore", TYPED)]
    );
}

#[test]
fn the_steps_of_a_skill_run_a_repetition_led_to_run_without_swarm() {
    for (of_loop, tools) in [(true, LOOPED), (false, TYPED)] {
        let mut screen = LoopScreen::new("");
        let session = screen.session();
        screen
            .app
            .inner
            .start_skill_run(&session, "goal", of_loop)
            .unwrap();
        screen.until(|screen| screen.fake.holds_turn());
        assert_eq!(screen.sent()[0].1, tools);
    }
}
