#![allow(clippy::unwrap_used)]

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};

use super::*;
use crate::mcp::write::Change;
use crate::mcp::{Scope, Status};

fn server(name: &str, transport: &str, status: Status, wins: bool) -> Server {
    Server {
        name: name.into(),
        scope: Some(if status == Status::Overridden {
            Scope::User
        } else {
            Scope::Project
        }),
        transport: transport.into(),
        enabled: status != Status::Off,
        status,
        wins,
    }
}

fn overview() -> Overview {
    Overview {
        servers: vec![
            server("files", "stdio", Status::Connected(3), true),
            server("files", "stdio", Status::Overridden, false),
            server("web", "http", Status::Failed, false),
        ],
        note: None,
        broken: Vec::new(),
    }
}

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

/// The actions of typing `text`, without the skill lists it asks for.
fn typed(model: &mut Model, text: &str) -> Vec<McpAction> {
    text.chars()
        .filter_map(|c| match press(model, KeyCode::Char(c)) {
            Some(Action::Mcp(action)) => Some(action),
            _ => None,
        })
        .collect()
}

fn run(model: &mut Model, line: &str) -> Option<Action> {
    typed(model, line);
    press(model, KeyCode::Enter)
}

fn reply(request: u64, print: bool) -> Value {
    json!({"request": request, "print": print, "sessionId": "a", "workspace": "/w",
        "overview": overview()})
}

/// `/mcp`, with its reply.
fn open(model: &mut Model) {
    let Some(Action::Mcp(McpAction::Overview { request, .. })) = run(model, "/mcp") else {
        panic!("no overview");
    };
    model.apply_event("tui.mcp", &reply(request, false));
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

fn last_card(model: &Model) -> &str {
    &model.transcript("n-a").last().unwrap().text
}

#[test]
fn the_list_shows_one_row_per_entry_with_its_columns() {
    let mut model = model();
    open(&mut model);
    let screen = screen(&model, 100, 24);
    for row in [
        "files  project  stdio  on  connected · 3 tools · wins (project)",
        "files  user     stdio  on  overridden",
        "web    project  http   on  failed",
    ] {
        assert!(screen.contains(row), "{row}: {screen}");
    }
}

#[test]
fn the_list_and_the_table_name_broken_files_and_the_login_hint() {
    let mut model = model();
    let Some(Action::Mcp(McpAction::Overview { request, .. })) = run(&mut model, "/mcp") else {
        panic!("no overview");
    };
    let mut payload = reply(request, false);
    payload["overview"]["broken"] = json!(["/w/.mcp.json"]);
    model.apply_event("tui.mcp", &payload);
    let shown = screen(&model, 100, 24);
    assert!(shown.contains("failed · /mcp login web"), "{shown}");
    assert!(shown.contains("broken: /w/.mcp.json"), "{shown}");
    press(&mut model, KeyCode::Esc);

    let Some(Action::Mcp(McpAction::Overview { request, .. })) = run(&mut model, "/mcp list")
    else {
        panic!("no overview");
    };
    let mut payload = reply(request, true);
    payload["overview"]["broken"] = json!(["/w/.mcp.json"]);
    model.apply_event("tui.mcp", &payload);
    let card = last_card(&model);
    assert!(card.contains("failed · /mcp login web"), "{card}");
    assert!(card.contains("\nbroken: /w/.mcp.json"), "{card}");
}

#[test]
fn a_narrow_screen_wraps_a_row_and_keeps_its_status() {
    let mut model = model();
    open(&mut model);
    let screen = screen(&model, 40, 24);
    let words: Vec<_> = screen.split_whitespace().collect();
    assert!(words.join(" ").contains("wins (project)"), "{screen}");
    assert!(screen.contains("overridden"), "{screen}");
    assert!(screen.contains("failed"), "{screen}");
}

#[test]
fn enter_opens_the_actions_of_the_winning_entry() {
    let mut model = model();
    open(&mut model);
    press(&mut model, KeyCode::Down);
    assert_eq!(press(&mut model, KeyCode::Enter), None);
    assert!(model.notice.as_deref().unwrap().contains("overridden"));
    press(&mut model, KeyCode::Down);
    assert_eq!(press(&mut model, KeyCode::Enter), None);
    let drawn = screen(&model, 80, 24);
    assert!(drawn.contains("/mcp web"), "{drawn}");
    let list = model.choices.as_ref().unwrap();
    let actions: Vec<_> = list.matches().map(|c| c.value.as_str()).collect();
    assert_eq!(actions, ["test", "login", "logout", "disable", "remove"]);
    press(&mut model, KeyCode::Down);
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        Some(Action::Mcp(McpAction::Login {
            workspace: "/w".into(),
            name: "web".into()
        }))
    );
    assert!(model.choices.is_none());
    assert_eq!(model.focus, Focus::Input);
}

#[test]
fn a_stdio_server_has_no_login_and_a_test_becomes_a_card() {
    let mut model = model();
    open(&mut model);
    press(&mut model, KeyCode::Enter);
    let list = model.choices.as_ref().unwrap();
    let actions: Vec<_> = list.matches().map(|c| c.value.as_str()).collect();
    assert_eq!(actions, ["test", "disable", "remove"]);
    assert!(matches!(
        press(&mut model, KeyCode::Enter),
        Some(Action::Mcp(McpAction::Test { name, .. })) if name == "files"
    ));
    model.apply_event(
        "tui.mcp.output",
        &json!({"sessionId": "a", "text": "jcode mcp test files: ok"}),
    );
    assert_eq!(last_card(&model), "jcode mcp test files: ok");
    assert_eq!(model.notice, None);
}

#[test]
fn esc_closes_the_list_and_drops_the_reply() {
    let mut model = model();
    let Some(Action::Mcp(McpAction::Overview { request, .. })) = run(&mut model, "/mcp") else {
        panic!("no overview");
    };
    assert_eq!(press(&mut model, KeyCode::Esc), None);
    model.apply_event("tui.mcp", &reply(request, false));
    assert!(model.choices.is_none());
}

#[test]
fn list_prints_the_table_without_a_list() {
    let mut model = model();
    let Some(Action::Mcp(McpAction::Overview { request, print, .. })) =
        run(&mut model, "/mcp list")
    else {
        panic!("no overview");
    };
    assert!(print);
    assert_eq!(model.notice.as_deref(), Some("Reading the MCP servers…"));
    assert_eq!(model.transcript("n-a"), [], "progress is no failure");
    model.apply_event("tui.mcp", &reply(request, true));
    assert_eq!(model.notice, None);
    assert!(model.choices.is_none());
    assert_eq!(last_card(&model), overview().table());
}

#[test]
fn subcommands_run_directly() {
    for (line, expected) in [
        ("/mcp test web", "Test"),
        ("/mcp login web", "Login"),
        ("/mcp logout web", "Logout"),
        ("/mcp add web -- cmd", "Add"),
        ("/mcp remove web", "Change"),
    ] {
        let mut model = model();
        let action = run(&mut model, line);
        assert!(
            matches!(&action, Some(Action::Mcp(action)) if format!("{action:?}").starts_with(expected)),
            "{line}: {action:?}"
        );
    }
}

#[test]
fn typed_changes_carry_their_name_scope_and_change() {
    for (line, name, scope, change) in [
        ("/mcp remove web", "web", Scope::User, Change::Remove),
        (
            "/mcp enable web --scope project",
            "web",
            Scope::Project,
            Change::Enable,
        ),
        (
            "/mcp disable --scope user web",
            "web",
            Scope::User,
            Change::Disable,
        ),
    ] {
        let mut model = model();
        assert_eq!(
            run(&mut model, line),
            Some(Action::Mcp(McpAction::Change {
                session_id: Some("a".into()),
                workspace: "/w".into(),
                name: name.into(),
                scope,
                change,
            })),
            "{line}"
        );
    }
    for line in [
        "/mcp remove --scope project",
        "/mcp remove web --scope",
        "/mcp remove web --scope claude",
    ] {
        let mut model = model();
        assert_eq!(run(&mut model, line), None, "{line}");
        assert!(model.transcript("n-a")[0].text.contains("Usage"), "{line}");
    }
}

#[test]
fn a_typed_add_keeps_quoted_words() {
    let mut model = model();
    let line = "/mcp add x --header 'Authorization: Bearer ${T}' --url https://h/";
    let Some(Action::Mcp(McpAction::Add { server, .. })) = run(&mut model, line) else {
        panic!("no add");
    };
    assert_eq!(
        server,
        crate::mcp::write::parse_add("x --header 'Authorization: Bearer ${T}' --url https://h/")
            .unwrap()
    );
}

#[test]
fn a_refused_add_shows_and_keeps_no_value() {
    let mut model = model();
    let line = "/mcp add x --env API_KEY=hunter2-literal -- cmd";
    assert_eq!(run(&mut model, line), None);
    let shown = screen(&model, 100, 24);
    assert!(shown.contains("API_KEY looks like a secret"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
    press(&mut model, KeyCode::Up);
    assert!(
        !model.input.text().contains("hunter2"),
        "{}",
        model.input.text()
    );
}

#[test]
fn only_typed_input_changes_the_config() {
    // What a `/loop` sends goes to the model, also when it looks like a command.
    let mut model = model();
    for line in ["/mcp add x -- cmd", "/mcp remove x"] {
        assert!(
            matches!(model.send_input(line), Some(Action::Send { .. })),
            "{line}"
        );
    }
}

#[test]
fn a_server_offers_the_changes_of_its_scope() {
    let changes = |status: Status, scope: Option<Scope>| {
        let mut model = model();
        let Some(Action::Mcp(McpAction::Overview { request, .. })) = run(&mut model, "/mcp") else {
            panic!("no overview");
        };
        let mut entry = server("files", "stdio", status, false);
        entry.scope = scope;
        let mut payload = reply(request, false);
        payload["overview"]["servers"] = json!([entry]);
        model.apply_event("tui.mcp", &payload);
        press(&mut model, KeyCode::Enter);
        let shown = screen(&model, 100, 24);
        (model, shown)
    };

    let (mut model, shown) = changes(Status::Connected(1), Some(Scope::Project));
    assert!(
        shown.contains("disable") && shown.contains("remove"),
        "{shown}"
    );
    assert!(
        shown.contains("in .mcp.json, after eht is run again"),
        "{shown}"
    );
    press(&mut model, KeyCode::Down);
    assert!(matches!(
        press(&mut model, KeyCode::Enter),
        Some(Action::Mcp(McpAction::Change { name, scope: Scope::Project, change: Change::Disable, .. }))
            if name == "files"
    ));

    let (mut model, shown) = changes(Status::Off, Some(Scope::User));
    assert!(
        shown.contains("enable") && !shown.contains("disable"),
        "{shown}"
    );
    press(&mut model, KeyCode::Down);
    press(&mut model, KeyCode::Down);
    assert!(matches!(
        press(&mut model, KeyCode::Enter),
        Some(Action::Mcp(McpAction::Change {
            scope: Scope::User,
            change: Change::Remove,
            ..
        }))
    ));

    for scope in [Some(Scope::Claude), None] {
        let (_, shown) = changes(Status::Connected(1), scope);
        assert!(
            !shown.contains("disable") && !shown.contains("remove"),
            "{shown}"
        );
    }
}

#[test]
fn completion_offers_the_command_then_subcommands_then_server_names() {
    let mut model = model();
    let words = |model: &Model| -> Vec<String> {
        let offered = model.suggestions();
        offered.iter().map(|s| s.word.to_string()).collect()
    };
    typed(&mut model, "/mc");
    assert_eq!(words(&model), ["mcp"]);
    press(&mut model, KeyCode::Tab);
    assert_eq!(model.input, "/mcp ");
    assert_eq!(
        words(&model),
        [
            "list", "test", "login", "logout", "add", "remove", "enable", "disable"
        ]
    );
    typed(&mut model, "te");
    press(&mut model, KeyCode::Tab);
    assert_eq!(model.input, "/mcp test ");

    model.input.clear();
    let asked = typed(&mut model, "/mcp login ");
    assert_eq!(
        asked,
        [McpAction::Names {
            workspace: "/w".into()
        }]
    );
    model.apply_event(
        "tui.mcp",
        &json!({"workspace": "/w", "overview": overview()}),
    );
    assert_eq!(words(&model), ["web"], "only a remote server has a login");
    typed(&mut model, "w");
    // As with a command, Enter completes the highlighted word and runs it.
    assert!(matches!(
        press(&mut model, KeyCode::Enter),
        Some(Action::Mcp(McpAction::Login { name, .. })) if name == "web"
    ));

    for subcommand in ["test", "remove", "enable", "disable"] {
        model.input.clear();
        typed(&mut model, &format!("/mcp {subcommand} "));
        assert_eq!(words(&model), ["files", "web"], "{subcommand}");
    }
}

#[test]
fn a_bare_mcp_with_a_space_opens_the_list() {
    let mut model = model();
    assert!(matches!(
        run(&mut model, "/mcp "),
        Some(Action::Mcp(McpAction::Overview { print: false, .. }))
    ));
}

#[test]
fn enter_takes_the_highlighted_server_before_a_letter_is_typed() {
    let mut model = model();
    typed(&mut model, "/mcp login ");
    model.apply_event(
        "tui.mcp",
        &json!({"workspace": "/w", "overview": overview()}),
    );
    assert!(matches!(
        press(&mut model, KeyCode::Enter),
        Some(Action::Mcp(McpAction::Login { name, .. })) if name == "web"
    ));
}

#[test]
fn a_typed_test_says_that_it_runs_and_reports_no_failure() {
    let mut model = model();
    run(&mut model, "/mcp test web");
    assert_eq!(model.notice.as_deref(), Some("Testing web…"));
    assert_eq!(model.transcript("n-a"), []);
}
