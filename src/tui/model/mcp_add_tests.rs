#![allow(clippy::unwrap_used)]

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;

use super::*;

fn model() -> Model {
    let mut model = Model::new("/w".into(), crate::types::VisibilitySettings::default());
    model.apply_event(
        "sessions",
        &json!({"sessions": [{
            "id": "a", "provider": "auto", "status": "idle", "nativeRef": "n-a",
            "createdAt": "2026-12-19T00:00:00.000Z", "workspace": {"path": "/w"},
            "model": null, "fastMode": false, "reasoningEffort": null,
            "capabilities": {
                "supportsNativePlanMode": false, "supportsMidSessionModelSwitch": true,
                "supportsPerToolDisable": true, "supportsCustomToolApi": true,
                "supportsPermissionCallback": false, "nativeSessionStoreVerified": true
            }
        }]}),
    );
    model
}

fn press(model: &mut Model, code: KeyCode) -> Option<Action> {
    model.on_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn typed(model: &mut Model, text: &str) {
    for c in text.chars() {
        press(model, KeyCode::Char(c));
    }
}

/// Type `text` and press Enter.
fn enter(model: &mut Model, text: &str) -> Option<Action> {
    typed(model, text);
    press(model, KeyCode::Enter)
}

fn opened() -> Model {
    let mut model = model();
    assert_eq!(enter(&mut model, "/mcp add"), None);
    assert_eq!(step(&model), Some(Step::Name));
    model
}

fn step(model: &Model) -> Option<Step> {
    model.mcp_add.as_ref().map(|wizard| wizard.step)
}

fn error(model: &Model) -> &str {
    model.mcp_add.as_ref().unwrap().error.as_deref().unwrap()
}

fn screen(model: &Model, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| crate::tui::view::draw(frame, model))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    buffer
        .content
        .chunks(usize::from(width))
        .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
        .collect::<Vec<String>>()
        .join("\n")
}

/// Up to the confirmation of a stdio server `files`.
fn confirm_stdio(env: &[&str], scope: usize) -> Model {
    let mut model = opened();
    enter(&mut model, "files");
    press(&mut model, KeyCode::Enter);
    enter(&mut model, "npx -y 'my server'");
    for pair in env {
        enter(&mut model, pair);
    }
    press(&mut model, KeyCode::Enter);
    for _ in 0..scope {
        press(&mut model, KeyCode::Down);
    }
    press(&mut model, KeyCode::Enter);
    assert_eq!(step(&model), Some(Step::Confirm));
    model
}

fn added(action: Option<Action>) -> NewServer {
    let Some(Action::Mcp(McpAction::Add {
        session_id,
        workspace,
        server,
    })) = action
    else {
        panic!("no add");
    };
    assert_eq!(
        (session_id.as_deref(), workspace.as_str()),
        (Some("a"), "/w")
    );
    server
}

#[test]
fn the_steps_of_a_stdio_server_write_what_the_typed_command_writes() {
    let mut model = opened();
    let shows = |model: &Model, texts: &[&str]| {
        let shown = screen(model, 90, 30);
        for text in texts {
            assert!(shown.contains(text), "{text}: {shown}");
        }
    };
    shows(&model, &["name (1/6)", "Name of the server:", "Esc cancel"]);
    enter(&mut model, "files");
    shows(&model, &["type (2/6)", "› 1. stdio", "2. http"]);
    press(&mut model, KeyCode::Enter);
    shows(&model, &["command (3/6)"]);
    enter(&mut model, "npx -y 'my server'");
    shows(&model, &["environment (4/6)", "NAME=VALUE"]);
    enter(&mut model, "API_KEY=${API_KEY}");
    enter(&mut model, "MODE=fast");
    shows(&model, &["added: API_KEY", "added: MODE"]);
    press(&mut model, KeyCode::Enter);
    shows(&model, &["scope (5/6)", "› 1. user", "2. project"]);
    press(&mut model, KeyCode::Enter);
    shows(
        &model,
        &[
            "confirm (6/6)",
            "Write this server? [y/N]",
            "jcode's mcp.json (user)",
            r#""command": "npx""#,
            r#""my server""#,
            r#""API_KEY": "${API_KEY}""#,
            r#""MODE": "fast""#,
        ],
    );
    let server = added(press(&mut model, KeyCode::Char('y')));
    assert_eq!(
        server,
        write::parse_add("files --env 'API_KEY=${API_KEY}' --env MODE=fast -- npx -y 'my server'")
            .unwrap()
    );
    assert_eq!(model.mcp_add.as_ref().map(|w| w.step), None);
    assert_eq!(model.focus, Focus::Input);
    assert!(model.input.is_empty());
}

#[test]
fn the_steps_of_an_http_server_in_the_project() {
    let mut model = opened();
    enter(&mut model, "web");
    enter(&mut model, "2");
    enter(&mut model, "https://example.com/mcp");
    assert_eq!(step(&model), Some(Step::Pairs));
    enter(&mut model, "Authorization: Bearer ${TRACKER_TOKEN}");
    press(&mut model, KeyCode::Enter);
    press(&mut model, KeyCode::Down);
    press(&mut model, KeyCode::Enter);
    let shown = screen(&model, 100, 30);
    for text in [
        "/w/.mcp.json (project)",
        r#""type": "http""#,
        "Bearer ${TRACKER_TOKEN}",
        "eht must be run again",
    ] {
        assert!(shown.contains(text), "{text}: {shown}");
    }
    assert_eq!(
        added(press(&mut model, KeyCode::Char('y'))),
        write::parse_add(
            "web --scope project --header 'Authorization: Bearer ${TRACKER_TOKEN}' \
             --url https://example.com/mcp"
        )
        .unwrap()
    );
}

#[test]
fn invalid_input_is_explained_and_can_be_typed_again() {
    let mut model = opened();
    enter(&mut model, "-bad name");
    assert!(error(&model).starts_with("A server name"));
    assert!(screen(&model, 90, 30).contains("A server name"));
    // The text stays, to be corrected.
    assert_eq!(model.mcp_add.as_ref().unwrap().input, "-bad name");
    for _ in 0.."-bad name".len() {
        press(&mut model, KeyCode::Backspace);
    }
    enter(&mut model, "ok");
    press(&mut model, KeyCode::Enter);
    for (line, refusal) in [
        ("", "A command is needed"),
        ("-x", "A command is needed"),
        ("cmd 'open", "A quote is not closed"),
    ] {
        model.mcp_add.as_mut().unwrap().input.clear();
        enter(&mut model, line);
        assert_eq!(step(&model), Some(Step::Target), "{line}");
        assert!(error(&model).contains(refusal), "{line}: {}", error(&model));
    }
    model.mcp_add.as_mut().unwrap().input.clear();
    enter(&mut model, "cmd");
    for (pair, refusal) in [
        ("NOEQUALS", "env needs NAME=VALUE"),
        ("1A=x", "env needs NAME=VALUE"),
    ] {
        enter(&mut model, pair);
        assert!(error(&model).contains(refusal), "{pair}: {}", error(&model));
    }
    enter(&mut model, "A=1");
    assert_eq!(model.mcp_add.as_ref().unwrap().error, None);
    enter(&mut model, "a=2");
    assert!(error(&model).contains("given twice"));

    let mut model = opened();
    enter(&mut model, "web");
    enter(&mut model, "2");
    enter(&mut model, "ftp://example.com");
    assert!(error(&model).contains("http:// or https://"));
    model.mcp_add.as_mut().unwrap().input.clear();
    enter(&mut model, "https://example.com");
    enter(&mut model, "no colon");
    assert!(error(&model).contains("header needs 'Name: value'"));
}

#[test]
fn a_literal_secret_is_refused_where_it_is_typed_and_is_not_kept() {
    for (transport, target, pair) in [
        ("1", "cmd", "API_KEY=hunter2-literal"),
        (
            "2",
            "https://example.com",
            "Authorization: Bearer hunter2-literal",
        ),
    ] {
        let mut model = opened();
        enter(&mut model, "x");
        enter(&mut model, transport);
        enter(&mut model, target);
        enter(&mut model, pair);
        assert_eq!(step(&model), Some(Step::Pairs));
        assert!(error(&model).contains("looks like a secret"));
        assert!(model.mcp_add.as_ref().unwrap().input.is_empty());
        let shown = screen(&model, 100, 30);
        assert!(!shown.contains("hunter2"), "{shown}");
        press(&mut model, KeyCode::Esc);
        assert!(
            model
                .transcript("n-a")
                .iter()
                .all(|entry| !entry.text.contains("hunter2"))
        );
    }
}

#[test]
fn esc_at_any_step_writes_nothing() {
    let keys = [
        "files", "", "cmd", "", "", // name, type, command, env, scope
    ];
    for taken in 0..=keys.len() {
        let mut model = opened();
        for text in &keys[..taken] {
            assert_eq!(enter(&mut model, text), None);
        }
        assert_eq!(press(&mut model, KeyCode::Esc), None);
        assert_eq!(step(&model), None, "{taken}");
        assert_eq!(model.focus, Focus::Input);
        let last = model.transcript("n-a").last().unwrap();
        assert_eq!(last.text, "Cancelled; nothing changed");
    }
}

#[test]
fn the_confirmation_takes_no_for_an_answer_and_ctrl_c_cancels() {
    for code in [KeyCode::Enter, KeyCode::Char('n')] {
        let mut model = confirm_stdio(&[], 0);
        assert_eq!(press(&mut model, code), None);
        assert_eq!(step(&model), None);
    }
    for c in ['c', 'd'] {
        let mut model = confirm_stdio(&[], 0);
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert_eq!(model.on_key(key), None);
        assert_eq!(step(&model), None, "{c}");
        assert!(!model.quit);
    }
}

#[test]
fn nothing_typed_in_the_steps_is_in_the_history() {
    let mut model = confirm_stdio(&["MODE=fast"], 0);
    press(&mut model, KeyCode::Char('y'));
    press(&mut model, KeyCode::Up);
    assert_eq!(model.input, "/mcp add");
    press(&mut model, KeyCode::Up);
    assert_eq!(model.input, "/mcp add");
}

#[test]
fn the_confirmation_masks_what_looks_like_a_credential() {
    let mut model = opened();
    enter(&mut model, "x");
    press(&mut model, KeyCode::Enter);
    enter(
        &mut model,
        "cmd --api-key opensesame sk-abcdefghijkl https://me:swordfish@h/?token=tulip",
    );
    enter(&mut model, "PWD_FILE=letmein");
    enter(&mut model, "OTHER=ghp_abcdefghijklmnop");
    press(&mut model, KeyCode::Enter);
    press(&mut model, KeyCode::Enter);
    let summary = model.mcp_add.as_ref().unwrap().summary().join("\n");
    for hidden in [
        "opensesame",
        "sk-abc",
        "swordfish",
        "tulip",
        "letmein",
        "ghp_",
    ] {
        assert!(!summary.contains(hidden), "{hidden}: {summary}");
    }
    assert!(summary.contains("--api-key"), "{summary}");
    // Masked on screen only: what is written is what was typed.
    let server = added(press(&mut model, KeyCode::Char('y')));
    assert_eq!(
        server,
        write::parse_add(
            "x --env PWD_FILE=letmein --env OTHER=ghp_abcdefghijklmnop -- cmd --api-key \
             opensesame sk-abcdefghijkl https://me:swordfish@h/?token=tulip"
        )
        .unwrap()
    );
}

#[test]
fn a_paste_goes_into_the_field_and_not_into_the_composer() {
    let mut model = opened();
    model.on_paste("files\n");
    assert_eq!(model.mcp_add.as_ref().unwrap().input, "files");
    assert!(model.input.is_empty());
    press(&mut model, KeyCode::Enter);
    model.on_paste("ignored");
    assert_eq!(step(&model), Some(Step::Transport));
    assert!(model.input.is_empty());
}

#[test]
fn a_question_that_arrives_does_not_take_the_keys() {
    let mut model = opened();
    model.apply_event(
        "tool.question",
        &json!({"requestId": "q1", "sessionRef": "n-a", "question": "pick?", "options": ["yes"]}),
    );
    assert_eq!(model.focus, Focus::McpAdd);
    press(&mut model, KeyCode::Tab);
    assert_eq!(model.focus, Focus::Question);
    assert!(screen(&model, 90, 30).contains("Tab to return to the steps"));
}

#[test]
fn a_narrow_screen_keeps_the_field_and_the_question_on_screen() {
    let mut model = opened();
    enter(&mut model, "files");
    press(&mut model, KeyCode::Enter);
    typed(
        &mut model,
        "npx -y @example/a-rather-long-server-package /tmp/end",
    );
    let shown = screen(&model, 40, 20);
    assert!(shown.contains("/tmp/end"), "{shown}");
    let model = confirm_stdio(&[], 1);
    let shown = screen(&model, 40, 24);
    assert!(shown.contains("Write this server? [y/N]"), "{shown}");
    assert!(shown.contains("y write"), "{shown}");
}
