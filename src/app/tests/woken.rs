//! Turns that the daemon starts while EHT is idle (ADR-0035).

use std::os::unix::fs::PermissionsExt as _;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::steering::Screen;
use super::*;
use crate::tui::model::Action;

pub(super) const REF: &str = "sdk-session";

/// Write the status file jcode keeps of a background task, as `fields` over one
/// that runs and wakes [`REF`] when it ends.
pub(super) fn task(screen: &Screen, name: &str, fields: &Value) {
    let mut task = json!({
        "task_id": name, "tool_name": "bash", "session_id": REF,
        "status": "running", "notify": true, "wake": true,
    });
    for (key, value) in fields.as_object().unwrap() {
        task[key] = value.clone();
    }
    std::fs::write(
        task_dir(screen).join(format!("{name}.status.json")),
        task.to_string(),
    )
    .unwrap();
}

fn task_dir(screen: &Screen) -> std::path::PathBuf {
    screen.workspace.path().join("tasks")
}

/// Whether EHT listens between turns.
fn listens(screen: &Screen, id: &str) -> bool {
    lock(&screen.app.inner.attached).contains_key(id)
}

/// A Session with a background task pending that had one turn of the user's,
/// with the real connections: one per turn, and EHT still attached after it.
/// `config` is the folder's config.
pub(super) fn attached(config: Option<&str>) -> (Screen, String) {
    let (mut screen, id) = opened(config);
    task(&screen, "pending", &json!({}));
    turn_of_the_user(&mut screen, "hello");
    (screen, id)
}

/// A resumed Session with no turn and no task yet.
pub(super) fn opened(config: Option<&str>) -> (Screen, String) {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app = app_with_sink(&fake, Arc::clone(&sink));
    let screen = Screen::on(app, sink, fake);
    if let Some(config) = config {
        let dir = screen.workspace.path().join(".eht");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.yaml"), config).unwrap();
        crate::trust::trust_for_tests(screen.workspace.path());
    }
    let id = screen.app.list_sessions()[0].id.clone();
    screen.app.resume_session(&id).unwrap();
    std::fs::create_dir_all(task_dir(&screen)).unwrap();
    *lock(&screen.app.inner.task_dir) = task_dir(&screen);
    (screen, id)
}

/// Run a turn of the user's to its end.
pub(super) fn turn_of_the_user(screen: &mut Screen, prompt: &str) {
    let before = lock(&screen.fake.state).sent_sessions.len();
    let was = lock(&screen.fake.state).hold_every_turn;
    lock(&screen.fake.state).hold_every_turn = true;
    screen.enter(prompt);
    wait_until(|| {
        lock(&screen.fake.state).sent_sessions.len() > before && screen.fake.holds_turn()
    });
    screen.fake.finish();
    lock(&screen.fake.state).hold_every_turn = was;
    until_status(screen, SessionStatus::Idle);
}

pub(super) fn until_status(screen: &mut Screen, status: SessionStatus) {
    screen.until(|screen| screen.app.list_sessions()[0].status == status);
}

fn wake(screen: &mut Screen) {
    assert!(screen.fake.wake(REF), "EHT is not attached");
    until_status(screen, SessionStatus::Running);
}

fn results(screen: &Screen) -> Vec<(String, String, Option<String>)> {
    lock(&screen.fake.state).tool_results.clone()
}

fn sent(screen: &Screen) -> Vec<String> {
    lock(&screen.fake.state).delivered.clone()
}

fn count(screen: &Screen, needle: &str) -> usize {
    screen.rows().matches(needle).count()
}

#[test]
fn a_woken_turn_is_shown_once_and_the_next_one_too() {
    let (mut screen, _) = attached(None);
    for words in ["first wake", "second wake"] {
        wake(&mut screen);
        screen.fake.say(words);
        screen.until(|screen| screen.rows().contains(words));
        // The status line names the model jcode woke, as in a turn of the user's.
        assert!(
            !screen.rows().contains("default model"),
            "{}",
            screen.rows()
        );
        screen.fake.finish();
        until_status(&mut screen, SessionStatus::Idle);
    }
    assert_eq!(count(&screen, "woken by jcode"), 2, "{}", screen.rows());
    assert_eq!(count(&screen, "first wake"), 1, "{}", screen.rows());
    assert_eq!(sent(&screen), ["hello"]);
}

#[test]
fn an_eht_tool_in_a_woken_turn_is_answered_under_the_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let script = |name: &str, body: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let gate = script(
        "gate.sh",
        "[ \"$JCODE_HOOK_TOOL_NAME\" = eht_question ] || exit 0\necho hook-denied >&2\nexit 2",
    );
    let marker = dir.path().join("observed");
    let observer = script(
        "observer.sh",
        &format!("echo \"$JCODE_HOOK_TOOL_NAME\" >> {}", marker.display()),
    );
    let config = format!(
        "hooks:\n  pre_tool: {}\n  post_tool: {}\n",
        gate.display(),
        observer.display()
    );
    let (mut screen, _) = attached(Some(&config));

    wake(&mut screen);
    screen.fake.call_tool("eht_html", json!({"blocks": []}));
    wait_until(|| results(&screen).len() == 1);
    assert_eq!(results(&screen)[0].2, None);
    screen
        .fake
        .call_tool("eht_question", json!({"question": "?"}));
    wait_until(|| results(&screen).len() == 2);
    assert!(
        results(&screen)[1]
            .2
            .as_ref()
            .unwrap()
            .contains("hook-denied")
    );
    wait_until(|| std::fs::read_to_string(&marker).is_ok_and(|text| text.contains("eht_html")));
    screen.fake.finish();
    until_status(&mut screen, SessionStatus::Idle);
}

#[test]
fn a_permission_and_a_question_of_a_woken_turn_reach_the_user() {
    let (mut screen, _) = attached(None);
    wake(&mut screen);
    screen.fake.ask_permission("request-1");
    until_status(&mut screen, SessionStatus::WaitingForInput);
    screen.until(|screen| screen.rows().contains("Allow bash?"));
    screen.fake.finish();
    until_status(&mut screen, SessionStatus::Idle);
}

#[test]
fn input_typed_during_a_woken_turn_joins_it() {
    let (mut screen, _) = attached(None);
    wake(&mut screen);
    screen.enter("and this");
    wait_until(|| !lock(&screen.fake.state).held.is_empty());
    screen.fake.inject();
    screen.until(|screen| screen.model.pending().next().is_none());
    screen.fake.finish();
    until_status(&mut screen, SessionStatus::Idle);
    assert_eq!(sent(&screen), ["hello", "and this"]);
    assert_eq!(lock(&screen.fake.state).sent_sessions.len(), 1);
}

#[test]
fn the_interrupt_key_cancels_a_woken_turn() {
    let (mut screen, id) = attached(None);
    wake(&mut screen);
    screen.until(|screen| screen.rows().contains("woken by jcode"));
    let action = screen
        .model
        .on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(action, Some(Action::Interrupt(id.clone())));
    screen.app.interrupt(&id).unwrap();
    until_status(&mut screen, SessionStatus::Idle);
    assert_eq!(lock(&screen.fake.state).cancel_count, 1);
    // A cancelled turn is not listened after: the next prompt attaches anew.
    wait_until(|| !screen.fake.is_attached(REF));
    turn_of_the_user(&mut screen, "after");
    assert_eq!(sent(&screen), ["hello", "after"]);
}

#[test]
fn a_prompt_sent_as_the_daemon_wakes_waits_for_that_turn() {
    for announced in [true, false] {
        let (mut screen, id) = attached(None);
        // Claim the Session for the user before the listener reads an event.
        if announced {
            let runs = lock(&screen.app.inner.runs);
            assert!(screen.fake.wake(REF));
            drop(runs);
        } else {
            assert!(screen.fake.wake_unannounced(REF));
        }
        lock(&screen.fake.state).hold_every_turn = true;
        screen.enter("next");
        if !announced {
            wait_until(|| screen.app.list_sessions()[0].status == SessionStatus::Running);
            screen.fake.announce_wake();
        }
        screen.fake.say("from the daemon");
        screen.until(|screen| screen.rows().contains("from the daemon"));
        // Nothing is sent into the turn the daemon runs, as a prompt at least.
        assert_eq!(lock(&screen.fake.state).sent_sessions.len(), 1);
        screen.fake.call_tool("eht_html", json!({"blocks": []}));
        wait_until(|| results(&screen).len() == 1);
        screen.fake.finish();
        wait_until(|| sent(&screen).iter().any(|text| text == "next"));
        wait_until(|| screen.fake.holds_turn());
        screen.fake.say("answer");
        screen.until(|screen| screen.rows().contains("answer"));
        screen.fake.finish();
        until_status(&mut screen, SessionStatus::Idle);
        assert_eq!(count(&screen, "from the daemon"), 1, "{}", screen.rows());
        assert_eq!(count(&screen, "woken by jcode"), 1, "{}", screen.rows());
        assert_eq!(sent(&screen), ["hello", "next"]);
        assert_eq!(results(&screen).len(), 1);
        assert_eq!(screen.app.list_sessions()[0].id, id);
    }
}

#[test]
fn a_change_of_restrictions_stops_listening() {
    type Change = fn(&Screen, &str);
    let changes: [Change; 3] = [
        |screen, id| drop(screen.app.set_plan_mode(id, true).unwrap()),
        |screen, id| screen.app.set_mode(id, "plangoal").unwrap(),
        |screen, id| {
            screen.app.cycle_mode(id).unwrap();
        },
    ];
    for change in changes {
        let (mut screen, id) = attached(None);
        assert!(screen.fake.is_attached(REF));
        change(&screen, &id);
        wait_until(|| !screen.fake.is_attached(REF));
        assert!(!screen.fake.wake(REF));
        // The next turn gets the new restrictions on a new connection.
        turn_of_the_user(&mut screen, "plan");
    }
}

#[test]
fn a_config_that_now_plans_stops_a_woken_turn() {
    let (mut screen, _) = attached(Some(""));
    std::fs::write(
        screen.workspace.path().join(".eht/config.yaml"),
        "modes:\n  default: plangoal\n",
    )
    .unwrap();
    assert!(screen.fake.wake(REF));
    wait_until(|| lock(&screen.fake.state).cancel_count == 1);
    screen.until(|screen| screen.rows().contains("stopped a turn that jcode started"));
    assert_eq!(screen.app.list_sessions()[0].status, SessionStatus::Idle);
}

#[test]
fn a_folder_that_lost_its_trust_stops_a_woken_turn() {
    let (mut screen, _) = attached(None);
    std::fs::write(
        screen.workspace.path().join(".mcp.json"),
        r#"{"mcpServers":{"x":{"command":"true"}}}"#,
    )
    .unwrap();
    assert!(screen.fake.wake(REF));
    wait_until(|| lock(&screen.fake.state).cancel_count == 1);
    screen.until(|screen| screen.rows().contains("stopped a turn that jcode started"));
}

#[test]
fn new_and_open_stop_listening_and_let_a_woken_turn_end() {
    for leave in ["new", "open"] {
        let (mut screen, _) = attached(None);
        wake(&mut screen);
        let other = tempfile::tempdir().unwrap();
        let other = other.path().to_str().unwrap();
        if leave == "new" {
            screen
                .app
                .create_native_session(AUTO_PROVIDER, other)
                .unwrap();
        } else {
            screen.app.open_workspace(other).unwrap();
        }
        screen.fake.call_tool("eht_html", json!({"blocks": []}));
        wait_until(|| results(&screen).len() == 1);
        screen.fake.finish();
        wait_until(|| !screen.fake.is_attached(REF));
    }
    // Idle, they only stop listening.
    let (screen, _) = attached(None);
    let other = tempfile::tempdir().unwrap();
    screen
        .app
        .open_workspace(other.path().to_str().unwrap())
        .unwrap();
    wait_until(|| !screen.fake.is_attached(REF));
}

#[test]
fn after_a_loop_turn_eht_does_not_listen() {
    let (mut screen, id) = attached(None);
    screen.app.expect_repetition("loop-1");
    screen
        .app
        .accept_input(&id, "loop-1".into(), "again".into());
    lock(&screen.fake.state).hold_every_turn = true;
    screen.app.deliver_inputs(&id).unwrap();
    wait_until(|| screen.fake.holds_turn());
    screen.fake.finish();
    until_status(&mut screen, SessionStatus::Idle);
    wait_until(|| !screen.fake.is_attached(REF));
    // Nor after a later turn of the user's: the loop's work may still run.
    turn_of_the_user(&mut screen, "by hand");
    wait_until(|| !screen.fake.is_attached(REF));
}

#[test]
fn a_dropped_connection_is_said_once() {
    let (mut screen, _) = attached(None);
    screen.fake.restart_daemon();
    screen.until(|screen| screen.rows().contains("jcode closed the connection"));
    std::thread::sleep(Duration::from_millis(100));
    screen.sync();
    assert_eq!(count(&screen, "jcode closed the connection"), 1);
    assert_eq!(screen.app.list_sessions()[0].status, SessionStatus::Idle);
    turn_of_the_user(&mut screen, "again");
}

#[test]
fn quitting_cancels_a_woken_turn() {
    let (mut screen, _) = attached(None);
    wake(&mut screen);
    screen.app.shutdown();
    assert_eq!(lock(&screen.fake.state).cancel_count, 1);
    wait_until(|| !screen.fake.is_attached(REF));
}

#[test]
fn with_no_background_work_the_turn_leaves_nothing_attached() {
    let (mut screen, id) = opened(None);
    turn_of_the_user(&mut screen, "hello");
    assert!(!listens(&screen, &id));
    wait_until(|| !screen.fake.is_attached(REF));
}

#[test]
fn eht_stays_attached_only_for_a_task_that_can_wake_the_session() {
    for (fields, stays) in [
        (json!({}), true),
        (json!({"wake": false, "tool_name": "selfdev-build"}), true),
        // jcode reviews a long command that reports, wake or not.
        (json!({"wake": false}), true),
        (json!({"wake": false, "notify": false}), false),
        (
            json!({"wake": false, "notify": false, "stall_wake_seconds": 60}),
            true,
        ),
        (json!({"wake": false, "tool_name": "agentgrep"}), false),
        (json!({"session_id": "another"}), false),
        (json!({"status": "failed", "wake": false}), false),
        // Left "running" by a daemon that died.
        (json!({"owner_pid": i32::MAX}), false),
        (json!({"owner_pid": i32::MAX, "detached": true}), true),
    ] {
        let (mut screen, id) = opened(None);
        task(&screen, "t", &fields);
        turn_of_the_user(&mut screen, "hello");
        assert_eq!(listens(&screen, &id), stays, "{fields}");
    }
}

#[test]
fn after_the_woken_turn_with_nothing_pending_eht_detaches() {
    let (mut screen, id) = attached(None);
    task(&screen, "pending", &json!({"status": "completed"}));
    wake(&mut screen);
    screen.fake.finish();
    until_status(&mut screen, SessionStatus::Idle);
    wait_until(|| !screen.fake.is_attached(REF));
    assert!(!listens(&screen, &id));
}

#[test]
fn a_task_that_ends_without_a_wake_releases_the_connection() {
    let (screen, id) = attached(None);
    std::thread::sleep(Duration::from_millis(100));
    assert!(listens(&screen, &id), "released while the task runs");
    task(
        &screen,
        "pending",
        &json!({"status": "failed", "wake": false}),
    );
    wait_until(|| !screen.fake.is_attached(REF));
    assert!(!listens(&screen, &id));
}

#[test]
fn a_second_client_is_told_why_it_is_refused_until_nothing_is_pending() {
    let (mut screen, id) = attached(None);
    // Also after the connection went through a turn that jcode started and one
    // more of the user's.
    wake(&mut screen);
    screen.fake.finish();
    until_status(&mut screen, SessionStatus::Idle);
    turn_of_the_user(&mut screen, "more");
    let sink = Arc::new(Recorder::default());
    let second = app_with_sink(&screen.fake, Arc::clone(&sink));
    let other = second.seed_session(screen.workspace.path(), REF, SessionStatus::Idle);
    second.send_prompt(&other.id, "from the second").unwrap();
    wait_until(|| {
        sink.payloads("stream")
            .iter()
            .any(|payload| payload["error"] == true)
    });
    let errors: Vec<_> = sink
        .payloads("stream")
        .into_iter()
        .filter(|payload| payload["error"] == true)
        .map(|payload| payload["text"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        errors,
        [
            "another eht window is waiting for a background task in this session: close it, \
             or send again when the task is done"
        ]
    );
    assert_eq!(sent(&screen), ["hello", "more"]);

    task(
        &screen,
        "pending",
        &json!({"status": "failed", "wake": false}),
    );
    wait_until(|| !listens(&screen, &id));
    send_and_settle(&screen.fake, &second, &other.id);
}

#[test]
fn a_second_client_works_when_nothing_was_left_pending() {
    let (mut screen, _) = opened(None);
    turn_of_the_user(&mut screen, "hello");
    let second = app_with_sink(&screen.fake, Arc::new(Recorder::default()));
    let other = second.seed_session(screen.workspace.path(), REF, SessionStatus::Idle);
    send_and_settle(&screen.fake, &second, &other.id);
}
