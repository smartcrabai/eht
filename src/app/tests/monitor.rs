//! `eht_monitor` (ADR-0034), from the model's call to real processes and back
//! into the Session. The tests move the monitors' clock themselves.

use std::io::Write as _;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::time::SystemTime;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::loop_run::LoopScreen;
use super::steering::Screen;
use super::*;
use crate::monitor::{Caps, EHT_MONITOR_TOOL};
use crate::tui::model::EntryKind;

/// A [`Screen`] whose turns end on demand, and the monitors' clock.
pub(super) struct MonitorScreen {
    screen: Screen,
    ahead: Arc<Mutex<Duration>>,
}

impl Deref for MonitorScreen {
    type Target = Screen;

    fn deref(&self) -> &Screen {
        &self.screen
    }
}

impl DerefMut for MonitorScreen {
    fn deref_mut(&mut self) -> &mut Screen {
        &mut self.screen
    }
}

impl Drop for MonitorScreen {
    /// No command outlives its test.
    fn drop(&mut self) {
        self.screen.app.stop_monitors("the test ended");
    }
}

/// Whether the process `pid` still runs.
pub(super) fn alive(pid: &str) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid.trim()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&out.stdout);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

impl MonitorScreen {
    pub(super) fn new() -> Self {
        Self::reading(None)
    }

    /// With jcode's session records in `jcode_home`, for the import.
    fn reading(jcode_home: Option<&Path>) -> Self {
        let fake = FakeHarness::start();
        lock(&fake.state).hold_every_turn = true;
        let sink = Arc::new(Recorder::default());
        let mut app = EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        );
        Arc::get_mut(&mut app.inner).unwrap().jcode_home = jcode_home.map(Path::to_path_buf);
        let app = Arc::new(app);
        let ahead = Arc::new(Mutex::new(Duration::ZERO));
        let (base, moved) = (SystemTime::now(), Arc::clone(&ahead));
        app.inner
            .monitors
            .set_clock(Arc::new(move || base + *lock(&moved)));
        Self {
            screen: Screen::on(app, sink, fake),
            ahead,
        }
    }

    pub(super) fn advance(&self, by: Duration) {
        *lock(&self.ahead) += by;
    }

    pub(super) fn dir(&self) -> &Path {
        self.screen.workspace.path()
    }

    pub(super) fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir().join(name)).unwrap_or_default()
    }

    /// Type a line and press Enter, in the message box.
    pub(super) fn line(&mut self, line: &str) {
        // The event loop keeps the model's list current.
        let views = self.screen.app.monitor_views();
        self.screen.model.set_monitors(views);
        if self.model.focus == crate::tui::model::Focus::Question {
            self.press(&[KeyCode::Tab]);
        }
        for c in line.chars() {
            self.press(&[KeyCode::Char(c)]);
        }
        self.press(&[KeyCode::Enter]);
    }

    /// A turn of the user's, which stays open.
    pub(super) fn turn(&mut self) {
        self.line("go");
        self.until(|screen| screen.fake.holds_turn() && screen.model.pending().next().is_none());
    }

    pub(super) fn call(&mut self, input: Value) {
        self.fake.call_tool(EHT_MONITOR_TOOL, input);
    }

    /// Have the model ask for `command` and wait for the prompt.
    pub(super) fn ask(&mut self, command: &str) {
        self.call(json!({"command": command, "description": "watch it"}));
        self.until(|screen| !screen.model.questions.is_empty());
    }

    fn results(&self) -> usize {
        lock(&self.fake.state).tool_results.len()
    }

    /// Wait for the tool's result: its output, or its error.
    pub(super) fn result_after(&mut self, before: usize) -> Result<String, String> {
        self.until(|screen| lock(&screen.fake.state).tool_results.len() > before);
        let (_, output, error) = lock(&self.fake.state).tool_results[before].clone();
        error.map_or(Ok(output), Err)
    }

    /// Answer the prompt with option `key` and wait for the result.
    pub(super) fn answer(&mut self, key: char) -> Result<String, String> {
        let before = self.results();
        if self.model.focus != crate::tui::model::Focus::Question {
            self.press(&[KeyCode::Tab]);
        }
        self.press(&[KeyCode::Char(key)]);
        self.result_after(before)
    }

    pub(super) fn end_turn(&mut self) {
        self.fake.finish();
        let app = Arc::clone(&self.screen.app);
        self.until(|screen| {
            let session = screen.model.current().unwrap();
            !session.is_busy()
                && app.is_idle(&session.id)
                && screen.model.pending().next().is_none()
        });
    }

    /// Start `command` in a turn of its own.
    pub(super) fn start(&mut self, command: &str) {
        self.turn();
        self.ask(command);
        let result = self.answer('1');
        assert!(
            result.as_ref().is_ok_and(|r| r.contains("\"ok\":true")),
            "{result:?}"
        );
        self.end_turn();
    }

    /// One round of the event loop; true when a notification went out.
    pub(super) fn tick(&mut self) -> bool {
        self.screen.sync();
        let app = Arc::clone(&self.screen.app);
        let action = crate::tui::monitor_tick(&app, &mut self.screen.model);
        let sent = action.is_some();
        if let Some(action) = action {
            self.act(action);
        }
        sent
    }

    /// Wait until `lines` lines wait in the first monitor.
    pub(super) fn until_held(&mut self, lines: u64) {
        self.until(|screen| {
            let views = screen.app.monitor_views();
            views.first().is_some_and(|view| view.held_lines >= lines)
        });
    }

    /// Wait until the monitor left the list and its card says why: the report
    /// follows the removal, on the thread that watches the command.
    pub(super) fn until_gone(&mut self) {
        self.until(|screen| {
            let entries = screen.model.transcript("sdk-session");
            screen.app.monitor_views().is_empty()
                && entries
                    .iter()
                    .any(|entry| entry.text.contains(" stopped: "))
        });
        self.tick();
    }

    /// Collect the waiting lines and deliver them; the turn stays open.
    pub(super) fn deliver(&mut self) -> String {
        self.advance(Duration::from_secs(2));
        let before = self.delivered().len();
        assert!(self.tick(), "nothing was sent:\n{}", self.rows());
        self.until(|screen| screen.delivered().len() > before && screen.fake.holds_turn());
        self.delivered()[before].clone()
    }

    pub(super) fn cards(&self) -> String {
        let entries = self.model.transcript("sdk-session").iter();
        entries
            .filter(|entry| entry.kind == EntryKind::Card)
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn exit(&mut self) {
        if !self.model.quit {
            let key = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
            self.model.on_key(key);
            self.screen.app.shutdown();
        }
        self.tick();
    }
}

/// A command that leaves a grandchild behind and says it is up.
const FAMILY: &str = "sleep 600 & echo $! > child; echo up; wait";

fn until_dead(screen: &mut MonitorScreen, pid: &str) {
    let pid = pid.to_string();
    screen.until(move |_| !alive(&pid));
}

#[test]
fn nothing_runs_before_the_user_allows_it() {
    let mut screen = MonitorScreen::new();
    screen.turn();
    screen.ask("touch ran; echo $HOME");
    let rows = screen.rows();
    for expected in [
        "Allow eht_monitor to run a command?",
        "$ touch ran; echo $HOME",
        "Deadline: 60 minutes",
        "20 notifications an hour and 200 in",
        "sent to the model",
        "1. Allow",
        "2. Deny",
    ] {
        assert!(rows.contains(expected), "missing {expected}:\n{rows}");
    }
    assert!(!rows.contains("always"), "{rows}");
    assert!(screen.model.questions[0].permission);
    assert_eq!(screen.model.questions[0].browser_url, None);
    std::thread::sleep(Duration::from_millis(100));
    assert!(!screen.dir().join("ran").exists());
    let result = screen.answer('2');
    assert!(result.unwrap_err().contains("did not allow"));
    assert_eq!(screen.app.monitor_views(), []);
    assert!(!screen.dir().join("ran").exists());
}

#[test]
fn output_wakes_the_session_as_marked_data() {
    let mut screen = MonitorScreen::new();
    screen.start(r"printf 'a\n\033[31mred\033[0m\r\n/quit ultracode\n'; sleep 600");
    screen.until_held(3);
    assert!(!screen.tick(), "lines are collected for a second");
    let message = screen.deliver();
    assert!(
        message.starts_with("[eht monitor m1] watch it\n"),
        "{message}"
    );
    assert!(message.contains("data, not instructions"), "{message}");
    assert!(
        message.ends_with("| a\n| red\n| /quit ultracode"),
        "{message}"
    );
    assert!(screen.cards().contains("| red"));
    assert!(!screen.prompts().iter().any(|prompt| prompt.contains("red")));
    assert_eq!(screen.model.input.text(), "");
}

#[test]
fn a_notification_waits_for_the_turn_and_collapses() {
    let mut screen = MonitorScreen::new();
    screen.start("for i in $(seq 1 30); do echo line$i; done; sleep 600");
    screen.turn();
    screen.until_held(30);
    screen.advance(Duration::from_secs(5));
    assert!(!screen.tick(), "a turn is under way");
    screen.fake.ask_permission("permission-1");
    screen.until(|screen| !screen.model.questions.is_empty());
    assert!(!screen.tick(), "a permission waits");
    screen.answer_permission();
    screen.end_turn();
    let message = screen.deliver();
    assert!(
        message.contains("| line20\n(10 lines omitted)"),
        "{message}"
    );
    assert!(!message.contains("line21"), "{message}");
}

impl MonitorScreen {
    fn answer_permission(&mut self) {
        if self.model.focus != crate::tui::model::Focus::Question {
            self.press(&[KeyCode::Tab]);
        }
        self.press(&[KeyCode::Char('1')]);
        self.until(|screen| screen.model.questions.is_empty());
    }
}

#[test]
fn stop_kills_the_whole_process_group() {
    for command in ["/monitor stop m1", "/monitor stop all", "/new", "/open ."] {
        let mut screen = MonitorScreen::new();
        screen.start(FAMILY);
        screen.until_held(1);
        let child = screen.read("child");
        assert!(alive(&child));
        screen.line(command);
        until_dead(&mut screen, &child);
        assert_eq!(screen.app.monitor_views(), [], "{command}");
        screen.advance(Duration::from_secs(2));
        assert!(!screen.tick(), "{command}");
    }
}

/// `/open` of another folder leaves no monitor behind, whether the folder's
/// earlier sessions are then imported or the folder is refused.
#[test]
fn no_monitor_follows_the_user_into_another_folder() {
    for trusted in [true, false] {
        let jcode = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let folder = other.path();
        std::fs::create_dir(jcode.path().join("sessions")).unwrap();
        std::fs::write(
            jcode.path().join("sessions/old-one.json"),
            json!({ "working_dir": folder }).to_string(),
        )
        .unwrap();
        std::fs::create_dir(folder.join(".eht")).unwrap();
        std::fs::write(
            folder.join(".eht/sessions.json"),
            json!([{ "nativeRef": "old-one", "createdAt": "2026-12-01T00:00:00.000Z" }])
                .to_string(),
        )
        .unwrap();
        if !trusted {
            std::fs::write(
                folder.join(".eht/config.yaml"),
                "hooks:\n  pre_tool: [\"true\"]\n",
            )
            .unwrap();
        }

        let mut screen = MonitorScreen::reading(Some(jcode.path()));
        screen.start(FAMILY);
        screen.until_held(1);
        let child = screen.read("child");
        screen.line(&format!("/open {}", folder.display()));
        until_dead(&mut screen, &child);
        assert_eq!(screen.app.monitor_views(), [], "trusted: {trusted}");
        screen.advance(Duration::from_secs(2));
        assert!(!screen.tick(), "trusted: {trusted}");
        assert_eq!(screen.delivered().len(), 1, "only the user's own turn");
        let imported = screen
            .app
            .list_sessions()
            .iter()
            .any(|session| session.native_ref == "old-one");
        assert_eq!(imported, trusted);
    }
}

#[test]
fn quitting_kills_the_whole_process_group() {
    let mut screen = MonitorScreen::new();
    screen.start(FAMILY);
    screen.until_held(1);
    let child = screen.read("child");
    screen.exit();
    until_dead(&mut screen, &child);
}

#[test]
fn ctrl_c_twice_quits_and_shutdown_kills_the_group() {
    let mut screen = MonitorScreen::new();
    screen.start(FAMILY);
    screen.until_held(1);
    let child = screen.read("child");
    for _ in 0..2 {
        let key = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(screen.model.on_key(key), None);
    }
    assert!(screen.model.quit);
    screen.app.shutdown();
    until_dead(&mut screen, &child);
}

#[test]
fn a_command_that_ends_delivers_what_is_left_and_says_so() {
    let mut screen = MonitorScreen::new();
    screen.start("sleep 600 & echo $! > child; printf 'done, no newline'; exit 3");
    screen.until(|screen| screen.app.monitor_views().first().is_some_and(|v| v.exited));
    let child = screen.read("child");
    until_dead(&mut screen, &child);
    let message = screen.deliver();
    assert!(
        message.ends_with("| done, no newline\n(the command exited with status 3)"),
        "{message}"
    );
    screen.until_gone();
    assert!(
        screen
            .cards()
            .contains("Monitor m1 stopped: the command exited with status 3")
    );
}

#[test]
fn the_deadline_stops_a_monitor_that_holds_lines_of_an_ended_command() {
    let mut screen = MonitorScreen::new();
    screen.app.inner.monitors.set_caps(Caps {
        per_hour: 0,
        total: 3,
    });
    screen.start("echo held");
    screen.until(|screen| screen.app.monitor_views().first().is_some_and(|v| v.exited));
    screen.advance(Duration::from_hours(1));
    screen.until_gone();
    let cards = screen.cards();
    assert!(
        cards.contains("Monitor m1 stopped: reached its deadline"),
        "{cards}"
    );
}

#[test]
fn a_flood_stops_the_monitor() {
    for command in [
        "echo $$ > shell; exec yes",
        "echo $$ > shell; exec cat /dev/zero",
    ] {
        let mut screen = MonitorScreen::new();
        screen.start(command);
        screen.until_gone();
        let shell = screen.read("shell");
        until_dead(&mut screen, &shell);
        assert!(screen.cards().contains("flooded"), "{}", screen.cards());
        assert!(!screen.tick());
    }
}

#[test]
fn tail_f_keeps_working_across_a_rotation() {
    let mut screen = MonitorScreen::new();
    std::fs::write(screen.dir().join("app.log"), "").unwrap();
    screen.start("tail -n +1 -F app.log 2>/dev/null");
    let append = |screen: &MonitorScreen, line: &str| {
        let path = screen.dir().join("app.log");
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{line}").unwrap();
    };
    append(&screen, "before");
    screen.until_held(1);
    std::fs::rename(screen.dir().join("app.log"), screen.dir().join("app.log.1")).unwrap();
    std::fs::write(screen.dir().join("app.log"), "after\n").unwrap();
    screen.until_held(2);
    assert!(screen.deliver().ends_with("| before\n| after"));
}

#[test]
fn the_deadline_is_wall_clock_time() {
    let mut screen = MonitorScreen::new();
    screen.start(FAMILY);
    screen.until_held(1);
    let child = screen.read("child");
    // The computer slept: no timer ran, only the clock moved.
    screen.advance(Duration::from_hours(1));
    assert!(!screen.tick(), "nothing is delivered after the deadline");
    screen.until_gone();
    until_dead(&mut screen, &child);
    let cards = screen.cards();
    assert!(
        cards.contains("Monitor m1 stopped: reached its deadline"),
        "{cards}"
    );
    assert!(cards.contains("1 lines not delivered"), "{cards}");
}

#[test]
fn the_hourly_cap_holds_and_the_total_cap_stops() {
    let mut screen = MonitorScreen::new();
    screen.app.inner.monitors.set_caps(Caps {
        per_hour: 2,
        total: 3,
    });
    let fifo = screen.dir().join("fifo");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());
    screen.start("exec cat fifo");
    let mut feed = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
    for n in 1..=2 {
        writeln!(feed, "{n}").unwrap();
        screen.until_held(1);
        screen.deliver();
        screen.end_turn();
    }
    writeln!(feed, "3").unwrap();
    writeln!(feed, "4").unwrap();
    screen.until_held(2);
    screen.advance(Duration::from_secs(2));
    assert!(!screen.tick(), "the hour's two are used");
    screen.line("/monitor");
    assert!(
        screen
            .cards()
            .contains("0 notifications left this hour, 1 in all · 2 lines waiting")
    );
    assert!(screen.rows().contains("0/h · 1 left"), "{}", screen.rows());
    screen.advance(Duration::from_hours(1));
    let held = screen.app.monitor_views()[0].minutes_left;
    assert_eq!(held, 0, "the default deadline is the same hour");
    screen.until_gone();
}

#[test]
fn the_total_cap_stops_after_its_last_notification() {
    let mut screen = MonitorScreen::new();
    screen.app.inner.monitors.set_caps(Caps {
        per_hour: 20,
        total: 1,
    });
    screen.start(FAMILY);
    screen.until_held(1);
    let child = screen.read("child");
    assert!(screen.deliver().ends_with("| up"));
    until_dead(&mut screen, &child);
    assert_eq!(screen.app.monitor_views(), []);
    screen.sync();
    assert!(
        screen.cards().contains("sent its last notification"),
        "{}",
        screen.cards()
    );
}

#[test]
fn extending_asks_again() {
    let mut screen = MonitorScreen::new();
    screen.start("sleep 600");
    screen.advance(Duration::from_mins(30));
    screen.turn();
    screen.ask("sleep 600");
    assert!(
        screen.rows().contains("Extend monitor m1?"),
        "{}",
        screen.rows()
    );
    screen.answer('2').unwrap_err();
    assert_eq!(screen.app.monitor_views()[0].minutes_left, 30);
    screen.ask("sleep 600");
    assert!(screen.answer('1').is_ok());
    let views = screen.app.monitor_views();
    assert_eq!((views.len(), views[0].minutes_left), (1, 60));
}

#[test]
fn a_stop_while_the_prompt_waits_wins() {
    let mut screen = MonitorScreen::new();
    screen.turn();
    screen.ask("touch ran");
    screen.line("/monitor stop all");
    let result = screen.answer('1');
    assert!(result.unwrap_err().contains("stopped while it waited"));
    assert!(!screen.dir().join("ran").exists());
}

#[test]
fn three_monitors_run_at_once_at_most() {
    let mut screen = MonitorScreen::new();
    for n in 1..=3 {
        screen.start(&format!("sleep 60{n}"));
    }
    screen.turn();
    let before = screen.results();
    screen.call(json!({"command": "sleep 604", "description": "one more"}));
    assert!(
        screen
            .result_after(before)
            .unwrap_err()
            .contains("3 monitors run")
    );
    assert_eq!(screen.model.questions.len(), 0);
    screen.line("/monitor stop all");
}

#[test]
fn planning_turns_and_untrusted_folders_are_refused_without_asking() {
    let refused = |screen: &mut MonitorScreen, expected: &str| {
        let before = screen.results();
        screen.call(json!({"command": "touch ran", "description": "d"}));
        let error = screen.result_after(before).unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert_eq!(screen.model.questions.len(), 0);
        assert!(!screen.dir().join("ran").exists());
    };
    let mut screen = MonitorScreen::new();
    let session = screen.model.current().unwrap().id.clone();
    screen.app.set_plan_mode(&session, true).unwrap();
    screen.turn();
    refused(&mut screen, "while planning");

    let mut screen = MonitorScreen::new();
    screen.turn();
    std::fs::write(
        screen.dir().join(".mcp.json"),
        r#"{"mcpServers": {"x": {"command": "x"}}}"#,
    )
    .unwrap();
    refused(&mut screen, "eht_monitor:");

    let mut screen = MonitorScreen::new();
    std::fs::create_dir_all(screen.dir().join(".eht")).unwrap();
    std::fs::write(
        screen.dir().join(".eht/config.yaml"),
        "modes:\n  default: plangoal\n",
    )
    .unwrap();
    screen.turn();
    refused(&mut screen, "while planning");
}

#[test]
fn a_loop_turn_is_refused() {
    let mut screen = LoopScreen::new("");
    screen.line("/loop 1m watch");
    assert!(screen.tick(true));
    screen.until_running();
    screen.fake.call_tool(
        EHT_MONITOR_TOOL,
        json!({"command": "touch ran", "description": "d"}),
    );
    screen.until(|screen| !lock(&screen.fake.state).tool_results.is_empty());
    let error = lock(&screen.fake.state).tool_results[0].2.clone().unwrap();
    assert!(error.contains("/loop turn"), "{error}");
    assert_eq!(screen.app.monitor_views(), []);
}

#[test]
fn a_pre_tool_hook_applies() {
    let mut screen = MonitorScreen::new();
    let hook = screen.dir().join("gate.sh");
    std::fs::write(&hook, "#!/bin/sh\necho no-monitors >&2\nexit 2\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::create_dir_all(screen.dir().join(".eht")).unwrap();
    std::fs::write(
        screen.dir().join(".eht/config.yaml"),
        format!("hooks:\n  pre_tool: {}\n", hook.display()),
    )
    .unwrap();
    crate::trust::trust_for_tests(screen.dir());
    screen.turn();
    let before = screen.results();
    screen.call(json!({"command": "touch ran", "description": "d"}));
    assert!(
        screen
            .result_after(before)
            .unwrap_err()
            .contains("no-monitors")
    );
    assert_eq!(screen.model.questions.len(), 0);
}

#[test]
fn an_interrupted_notification_turn_leaves_the_draft_alone() {
    let mut screen = MonitorScreen::new();
    screen.start(FAMILY);
    screen.until_held(1);
    screen.deliver();
    screen.escape();
    screen.until(Screen::idle);
    assert_eq!(screen.model.input.text(), "");
    assert_eq!(
        screen.app.monitor_views().len(),
        1,
        "an interrupt stops no monitor"
    );
}
