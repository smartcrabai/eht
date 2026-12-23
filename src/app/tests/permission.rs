//! Permission requests of the daemon, answered in the dock.

use jcode_sdk::api::PermissionDecision::{self, Allow, AllowAlways, Deny};
use ratatui::crossterm::event::KeyCode::{self, Char, Down, Enter, Esc, Tab};

use super::steering::Screen;
use super::*;

fn answers(screen: &Screen) -> Vec<(String, PermissionDecision)> {
    lock(&screen.fake.state).permissions.clone()
}

fn asked() -> Screen {
    let mut screen = Screen::running(FakeHarness::start(), "permission");
    screen.until(|screen| screen.rows().contains("? Allow bash?"));
    screen
}

#[test]
fn a_permission_request_is_shown_and_answered() {
    let cases: [(&[KeyCode], PermissionDecision); 6] = [
        (&[Enter], Allow),
        (&[Char('1')], Allow),
        (&[Down, Enter], AllowAlways),
        (&[Char('2')], AllowAlways),
        (&[Down, Down, Enter], Deny),
        (&[Char('3')], Deny),
    ];
    for (keys, decision) in cases {
        let mut screen = asked();
        let rows = screen.rows();
        for expected in [
            "bash",
            "cargo test",
            "1. Allow",
            "2. Allow always",
            "3. Deny",
        ] {
            assert!(rows.contains(expected), "missing {expected}:\n{rows}");
        }
        assert!(screen.status(SessionStatus::WaitingForInput));
        screen.press(keys);
        screen.until(|screen| screen.rows().contains(&format!("• {decision:?}")));
        assert_eq!(answers(&screen), [("permission-1".into(), decision)]);
        assert!(screen.status(SessionStatus::Running));
        assert!(!screen.rows().contains("? Allow bash?"));
        screen.fake.finish();
        screen.until(Screen::idle);
    }
}

#[test]
fn a_request_does_not_take_the_keys_of_a_draft() {
    let mut screen = Screen::running(FakeHarness::start(), "permission");
    screen.type_text("draft ");
    screen.until(|screen| screen.rows().contains("? Allow bash?"));
    // Typed before the request was noticed.
    screen.type_text("1");
    assert_eq!(answers(&screen), []);
    assert_eq!(screen.model.input, "draft 1");
    // The dock takes no text, only a choice.
    screen.press(&[Tab]);
    screen.type_text("yes");
    screen.model.on_paste(" pasted");
    screen.press(&[Tab, Char('3')]);
    screen.until(|screen| !answers(screen).is_empty());
    assert_eq!(answers(&screen), [("permission-1".into(), Deny)]);
    assert_eq!(screen.model.input, "draft 1 pasted");
}

#[test]
fn several_requests_are_answered_one_by_one() {
    let mut screen = asked();
    screen.fake.ask_permission("permission-1");
    screen.fake.ask_permission("permission-2");
    screen.until(|screen| screen.rows().contains("1 more waiting"));
    screen.press(&[Enter]);
    assert!(screen.status(SessionStatus::WaitingForInput), "one is left");
    screen.press(&[Char('3')]);
    let expected = [
        ("permission-1".into(), Allow),
        ("permission-2".into(), Deny),
    ];
    assert_eq!(answers(&screen), expected);
    assert!(screen.status(SessionStatus::Running));
}

#[test]
fn a_failed_answer_asks_again() {
    let mut screen = asked();
    lock(&screen.fake.state).refuse_permissions = true;
    screen.press(&[Enter]);
    let notice = screen.model.notice.clone().unwrap();
    assert!(notice.contains("no `permissions` capability"), "{notice}");
    assert!(screen.rows().contains("? Allow bash?"));
    assert!(screen.status(SessionStatus::WaitingForInput));
    lock(&screen.fake.state).refuse_permissions = false;
    screen.press(&[Enter]);
    assert_eq!(answers(&screen), [("permission-1".into(), Allow)]);
}

#[test]
fn a_request_ends_with_its_turn() {
    let finish = |screen: &mut Screen| screen.fake.finish();
    let interrupt = |screen: &mut Screen| {
        screen.press(&[Esc]);
        assert!(
            screen.status(SessionStatus::WaitingForInput),
            "Esc belongs to the dock"
        );
        screen.press(&[Tab, Esc]);
    };
    let hang_up = |screen: &mut Screen| screen.fake.hang_up();
    for end in [&finish as &dyn Fn(&mut Screen), &interrupt, &hang_up] {
        let mut screen = asked();
        end(&mut screen);
        screen.until(|screen| !screen.rows().contains("? Allow bash?"));
        screen.until(|screen| lock(&screen.app.inner.runs).is_empty());
        screen.until(|screen| !screen.status(SessionStatus::WaitingForInput));
        assert_eq!(answers(&screen), []);
        assert!(lock(&screen.app.inner.pending).is_empty());
    }
}

#[test]
fn a_turn_that_ends_during_an_answer_leaves_nothing_open() {
    for round in 0..60 {
        let mut screen = asked();
        let request = screen.model.questions[0].request_id.clone();
        let session = screen.model.current().unwrap().id.clone();
        std::thread::scope(|scope| {
            let app = &screen.app;
            scope.spawn(|| app.answer_question(&request, "Allow"));
            if round % 2 == 0 {
                scope.spawn(|| screen.fake.finish());
            } else {
                scope.spawn(|| screen.fake.ask_permission("permission-2"));
                scope.spawn(|| app.interrupt(&session));
            }
        });
        screen.until(|screen| lock(&screen.app.inner.runs).is_empty());
        screen.sync();
        assert!(lock(&screen.app.inner.pending).is_empty());
        assert!(screen.model.questions.is_empty(), "round {round}");
        let status = screen.app.list_sessions()[0].status;
        assert_eq!(status, SessionStatus::Idle, "round {round}");
    }
}

#[test]
fn a_question_and_a_request_can_be_open_together() {
    let mut screen = asked();
    let session = screen.model.current().unwrap().id.clone();
    let question = ask(&screen.app, &session);
    screen.until(|screen| screen.rows().contains("1 more waiting"));
    screen.press(&[Char('1')]);
    assert_eq!(answers(&screen), [("permission-1".into(), Allow)]);
    assert!(screen.status(SessionStatus::WaitingForInput));
    screen.press(&[Char('2')]);
    assert_eq!(question.join().unwrap().unwrap(), json!("no"));
    assert!(screen.status(SessionStatus::Running));
}
