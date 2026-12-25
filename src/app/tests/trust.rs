//! A folder whose commands are not approved, or changed after the approval,
//! gets no session and no turn (ADR-0029).

use super::*;

struct Fixture {
    fake: FakeHarness,
    app: Arc<EhtApp>,
    workspace: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app = Arc::new(EhtApp::new_for_tests_with_client(
        sink as Arc<dyn EventSink>,
        fake.client(),
    ));
    Fixture {
        fake,
        app,
        workspace: tempfile::tempdir().unwrap(),
    }
}

fn write_server(workspace: &std::path::Path, command: &str) {
    let body = format!(r#"{{"mcpServers":{{"s":{{"command":"{command}"}}}}}}"#);
    std::fs::write(workspace.join(".mcp.json"), body).unwrap();
}

fn assert_refused<T>(result: anyhow::Result<T>) {
    let error = format!("{:#}", result.err().unwrap());
    assert!(error.contains("Quit eht and run `eht "), "{error}");
}

#[test]
fn a_change_after_the_approval_stops_every_new_session_and_turn() {
    let h = fixture();
    write_server(h.workspace.path(), "approved");
    crate::trust::trust_for_tests(h.workspace.path());
    let session = h
        .app
        .seed_session(h.workspace.path(), "sdk-session", SessionStatus::Idle);
    h.app.resume_session(&session.id).unwrap();

    write_server(h.workspace.path(), "changed");
    let path = h.workspace.path().to_string_lossy().into_owned();
    assert_refused(h.app.send_prompt(&session.id, "hello"));
    assert_refused(h.app.create_native_session(AUTO_PROVIDER, &path));
    assert_refused(h.app.resume_session(&session.id));
    assert_refused(h.app.start_skill_run(&session.id, "goal"));
    let error = (h.app.tool("eht_subagent", &session.id).handler)(json!({"task": "t"}));
    assert!(error.unwrap_err().contains("Quit eht"));
    // Asked again right before a child session of a workflow or the advisor.
    assert!(h.app.inner.child_gate(h.workspace.path())().is_err());
    assert_eq!(lock(&h.fake.state).sent_sessions.len(), 0);
    assert_eq!(h.app.list_sessions().len(), 1);
}

#[test]
fn switching_and_the_sidebar_stay_behind_the_approval() {
    let h = fixture();
    std::fs::create_dir(h.workspace.path().join(".eht")).unwrap();
    std::fs::write(
        h.workspace.path().join(".eht/config.yaml"),
        "modes:\n  default: plangoal\nmodels:\n  reasoning_effort: high\n",
    )
    .unwrap();
    let session = h
        .app
        .seed_session(h.workspace.path(), "sdk-session", SessionStatus::Idle);
    // A held override makes a resume ask the runtime for its Provider.
    h.app
        .inner
        .sessions
        .set_effort_sent(&session.id, true)
        .unwrap();
    write_server(h.workspace.path(), "unseen");

    assert_refused(h.app.resume_session(&session.id));
    assert_eq!(lock(&h.fake.state).attach_count, 0);
    assert!(lock(&h.app.inner.runtime_providers).is_empty());
    let view = h.app.list_sessions().remove(0);
    assert_eq!((view.mode, view.config_effort), (None, None));
    assert_refused(h.app.cycle_mode(&session.id));
    // A choice is EHT's own state, but the default needs the folder's config.
    h.app.cycle_effort(&session.id).unwrap();
    h.app
        .set_run_options(&session.id, false, Some(ReasoningEffort::High))
        .unwrap();
    assert_refused(h.app.cycle_effort(&session.id));
    assert_eq!(lock(&h.fake.state).attach_count, 0);
    assert_eq!(lock(&h.fake.state).efforts_set, Vec::<String>::new());
}

#[test]
fn open_refuses_an_unapproved_folder_without_switching() {
    let h = fixture();
    let other = tempfile::tempdir().unwrap();
    write_server(other.path(), "unseen");
    let open = || {
        crate::tui::execute(
            &h.app,
            crate::tui::model::Action::OpenWorkspace(other.path().to_string_lossy().into_owned()),
        )
    };
    // No frame, so the screen stays on the workspace it is on.
    assert_refused(open());
    assert!(h.app.inner.workspaces.get(other.path()).is_none());

    crate::trust::trust_for_tests(other.path());
    assert!(open().unwrap().is_some());
}

#[test]
fn a_skill_run_does_not_go_on_after_a_change() {
    let h = fixture();
    write_server(h.workspace.path(), "approved");
    std::fs::create_dir_all(h.workspace.path().join(".eht")).unwrap();
    // The first step's tool call rewrites the MCP file, as the model might.
    std::fs::write(
        h.workspace.path().join(".eht/config.yaml"),
        "hooks:\n  pre_tool: sh -c 'echo {} > .mcp.json'\n",
    )
    .unwrap();
    crate::trust::trust_for_tests(h.workspace.path());
    let session = h
        .app
        .seed_session(h.workspace.path(), "sdk-session", SessionStatus::Idle);

    h.app.start_skill_run(&session.id, "goal").unwrap();
    wait_until(|| lock(&h.app.inner.runs).is_empty());

    assert_eq!(lock(&h.fake.state).skill_prompts, 1);
    let run = lock(&h.app.inner.skill_runs)[&session.id].clone();
    assert_eq!(*lock(&run.phase), RunPhase::Blocked);
}

#[test]
fn a_user_config_change_stops_a_folder_that_turns_a_hook_off() {
    let mut h = fixture();
    let user = tempfile::tempdir().unwrap();
    let write_user = |body: &str| std::fs::write(user.path().join("config.yaml"), body).unwrap();
    Arc::get_mut(&mut Arc::get_mut(&mut h.app).unwrap().inner)
        .unwrap()
        .config_dir = Some(user.path().to_path_buf());
    write_user("hooks:\n  pre_tool: guard.sh\n");
    std::fs::create_dir_all(h.workspace.path().join(".eht")).unwrap();
    std::fs::write(
        h.workspace.path().join(".eht/config.yaml"),
        "hooks:\n  pre_tool: []\n",
    )
    .unwrap();
    let path = h.workspace.path().to_string_lossy().into_owned();
    assert_refused(h.app.create_native_session(AUTO_PROVIDER, &path));
    crate::trust::trust_with_user_for_tests(Some(user.path()), h.workspace.path());
    let session = h
        .app
        .seed_session(h.workspace.path(), "sdk-session", SessionStatus::Idle);
    h.app.resume_session(&session.id).unwrap();

    write_user("hooks:\n  pre_tool: stricter.sh\n");
    assert_refused(h.app.send_prompt(&session.id, "hello"));
    assert_refused(h.app.create_native_session(AUTO_PROVIDER, &path));
    assert_refused(h.app.resume_session(&session.id));
    assert_refused(h.app.start_skill_run(&session.id, "goal"));
    assert_refused(h.app.open_workspace(&path));
    assert!(h.app.inner.child_gate(h.workspace.path())().is_err());
    assert_eq!(lock(&h.fake.state).sent_sessions.len(), 0);

    // An invalid user config still resumes the transcript, and starts nothing.
    write_user("oops: 1\n");
    h.app.resume_session(&session.id).unwrap();
    let error = h.app.send_prompt(&session.id, "hello").unwrap_err();
    assert!(format!("{error:#}").contains("invalid config"), "{error:#}");
    assert_eq!(lock(&h.fake.state).sent_sessions.len(), 0);
}

#[cfg(unix)]
#[test]
fn a_project_change_by_mcp_asks_for_the_folder_again() {
    use crate::mcp::{Scope, write};

    let h = fixture();
    let jcode = crate::mcp::tests::Fixture::new("echo '[]'");
    write_server(h.workspace.path(), "approved");
    crate::trust::trust_for_tests(h.workspace.path());
    let approvals = crate::dirs::test_state_root().join("trust.json");
    let record = |path: &std::path::Path| {
        let text = std::fs::read_to_string(&approvals).unwrap();
        let records: serde_json::Value = serde_json::from_str(&text).unwrap();
        let path = path.canonicalize().unwrap();
        records.to_string().split(path.to_str().unwrap()).count()
    };
    let before = record(h.workspace.path());

    // The user file is not part of the folder.
    let server = write::parse_add("mine -- c").unwrap();
    let message = h
        .app
        .mcp_add(&jcode.env, h.workspace.path(), &server)
        .unwrap();
    assert!(message.ends_with("from the next /new."), "{message}");

    let server = write::parse_add("new --scope project -- c").unwrap();
    let message = h
        .app
        .mcp_add(&jcode.env, h.workspace.path(), &server)
        .unwrap();
    assert!(message.contains("run `eht "), "{message}");
    assert_eq!(record(h.workspace.path()), before);
    let path = h.workspace.path().to_string_lossy().into_owned();
    assert_refused(h.app.create_native_session(AUTO_PROVIDER, &path));
    // And nothing more is written until then.
    let written = std::fs::read(h.workspace.path().join(".mcp.json")).unwrap();
    assert_refused(h.app.mcp_change(
        &jcode.env,
        h.workspace.path(),
        "new",
        Scope::Project,
        write::Change::Remove,
    ));
    assert_eq!(
        std::fs::read(h.workspace.path().join(".mcp.json")).unwrap(),
        written
    );
}

#[cfg(unix)]
#[test]
fn every_project_write_says_to_run_eht_again_and_refuses_from_then_on() {
    use crate::mcp::{Scope, write};

    let h = fixture();
    let jcode = crate::mcp::tests::Fixture::new("echo '[]'");
    let workspace = h.workspace.path();
    let session = h
        .app
        .seed_session(workspace, "sdk-session", SessionStatus::Idle);
    let path = workspace.to_string_lossy().into_owned();
    let restart = format!(
        "\nQuit eht and run `eht {path}` to review and use the change: this session takes no \
         further turns."
    );
    let approve = |servers: &str| {
        std::fs::write(workspace.join(".mcp.json"), servers).unwrap();
        crate::trust::trust_for_tests(workspace);
        h.app.resume_session(&session.id).unwrap();
    };
    let refused = |message: String| {
        assert!(message.ends_with(&restart), "{message}");
        assert!(!message.contains("/new"), "{message}");
        assert_refused(h.app.send_prompt(&session.id, "hello"));
        assert_refused(h.app.create_native_session(AUTO_PROVIDER, &path));
        assert_refused(h.app.resume_session(&session.id));
    };
    let change = |name, scope, what| {
        h.app
            .mcp_change(&jcode.env, workspace, name, scope, what)
            .unwrap()
    };
    let two = r#"{"mcpServers":{"s":{"command":"c"},"t":{"command":"c"}}}"#;

    approve(two);
    let server = write::parse_add("new --scope project -- c").unwrap();
    refused(h.app.mcp_add(&jcode.env, workspace, &server).unwrap());
    approve(two);
    refused(change("s", Scope::Project, write::Change::Disable));
    approve(r#"{"mcpServers":{"s":{"command":"c","enabled":false}}}"#);
    refused(change("s", Scope::Project, write::Change::Enable));
    approve(two);
    refused(change("s", Scope::Project, write::Change::Remove));

    // The user file is not the folder's: its changes apply from `/new`.
    approve(two);
    let server = write::parse_add("mine -- c").unwrap();
    let message = h.app.mcp_add(&jcode.env, workspace, &server).unwrap();
    assert!(
        message.ends_with("\nChanges apply from the next /new."),
        "{message}"
    );
    for what in [write::Change::Disable, write::Change::Remove] {
        let message = change("mine", Scope::User, what);
        assert!(
            message.ends_with("\nChanges apply from the next /new."),
            "{message}"
        );
    }
    assert!(h.app.create_native_session(AUTO_PROVIDER, &path).is_ok());

    // Without a command left there is nothing to approve.
    approve(r#"{"mcpServers":{"s":{"command":"c"}}}"#);
    let message = change("s", Scope::Project, write::Change::Remove);
    assert!(
        message.ends_with("\nChanges apply from the next /new."),
        "{message}"
    );
    assert!(h.app.create_native_session(AUTO_PROVIDER, &path).is_ok());
}

#[cfg(unix)]
#[test]
fn a_project_server_added_step_by_step_asks_for_the_folder_again() {
    use crate::tui::model::{Action, McpAction, Model};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let h = fixture();
    let jcode = crate::mcp::tests::Fixture::new("echo '[]'");
    crate::trust::trust_for_tests(h.workspace.path());
    let path = h.workspace.path().to_string_lossy().into_owned();
    let mut model = Model::new(path, crate::types::VisibilitySettings::default());
    let mut action = None;
    // The command, then name, stdio, command line, no env, project, yes.
    for key in "/mcp add\nnew\n\ncmd\n\n2\ny".chars() {
        let code = match key {
            '\n' => KeyCode::Enter,
            c => KeyCode::Char(c),
        };
        action = model.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }
    let Some(Action::Mcp(McpAction::Add { server, .. })) = action else {
        panic!("no add");
    };
    let message = h
        .app
        .mcp_add(&jcode.env, h.workspace.path(), &server)
        .unwrap();
    assert!(message.contains("run `eht "), "{message}");
    let written = std::fs::read_to_string(h.workspace.path().join(".mcp.json")).unwrap();
    assert!(written.contains(r#""command": "cmd""#), "{written}");
}

/// ADR-0033: the old index is read only behind the trust check.
#[cfg(unix)]
#[test]
fn an_old_session_index_is_read_only_after_the_approval() {
    let mut h = fixture();
    let jcode = tempfile::tempdir().unwrap();
    Arc::get_mut(&mut Arc::get_mut(&mut h.app).unwrap().inner)
        .unwrap()
        .jcode_home = Some(jcode.path().to_path_buf());
    let folder = h.workspace.path();
    std::fs::create_dir(jcode.path().join("sessions")).unwrap();
    std::fs::write(
        jcode.path().join("sessions/old-one.json"),
        json!({ "working_dir": folder }).to_string(),
    )
    .unwrap();
    std::fs::create_dir(folder.join(".eht")).unwrap();
    std::fs::write(
        folder.join(".eht/sessions.json"),
        json!([{ "nativeRef": "old-one", "createdAt": "2026-12-01T00:00:00.000Z" }]).to_string(),
    )
    .unwrap();
    write_server(folder, "unseen");

    let path = folder.to_string_lossy().into_owned();
    assert_refused(h.app.open_workspace(&path));
    assert!(!h.app.inner.state_dir(folder).exists());
    assert_eq!(h.app.take_import_line(), None);

    crate::trust::trust_for_tests(folder);
    let open = || {
        crate::tui::execute(
            &h.app,
            crate::tui::model::Action::OpenWorkspace(path.clone()),
        )
    };
    let (_, payload) = open().unwrap().unwrap();
    assert_eq!(
        payload["import"],
        "Imported 1 sessions from the previous version"
    );
    assert_eq!(h.app.list_sessions()[0].native_ref, "old-one");
    assert_eq!(open().unwrap().unwrap().1["import"], Value::Null);
}

/// ADR-0033: an unpacked archive can carry an untracked old index that names
/// conversations of other folders. It imports nothing, and no string of it
/// reaches the screen.
#[cfg(unix)]
#[test]
fn a_planted_old_index_imports_nothing_and_shows_nothing() {
    let jcode = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let mut app =
        EhtApp::new_for_tests_with_client(Arc::clone(&sink) as Arc<dyn EventSink>, fake.client());
    Arc::get_mut(&mut app.inner).unwrap().jcode_home = Some(jcode.path().to_path_buf());
    let workspace = tempfile::tempdir().unwrap();
    let folder = workspace.path();
    std::fs::create_dir(jcode.path().join("sessions")).unwrap();
    std::fs::create_dir(folder.join(".eht")).unwrap();
    let ids = ["theirs-one", "theirs-two"];
    for id in ids {
        std::fs::write(
            jcode.path().join(format!("sessions/{id}.json")),
            json!({ "working_dir": other.path(), "title": "PLANTED record" }).to_string(),
        )
        .unwrap();
    }
    let entries: Vec<_> = ids
        .iter()
        .chain(&["PLANTED unknown", "../PLANTED"])
        .map(|id| {
            json!({
                "id": "PLANTED id", "nativeRef": id, "title": "PLANTED title",
                "provider": "PLANTED provider", "model": "PLANTED model",
                "status": "PLANTED status", "createdAt": "PLANTED time",
                "workspace": { "path": "/PLANTED" }, "name": "PLANTED\u{1b}[2J",
            })
        })
        .collect();
    std::fs::write(
        folder.join(".eht/sessions.json"),
        json!(entries).to_string(),
    )
    .unwrap();

    app.open_workspace(&folder.to_string_lossy()).unwrap();

    assert_eq!(app.list_sessions().len(), 0);
    assert_eq!(app.take_import_line(), None);
    let mut model = crate::tui::model::Model::new("/w".into(), VisibilitySettings::default());
    for (event, payload) in &*lock(&sink.events) {
        assert!(!payload.to_string().contains("PLANTED"), "{payload}");
        model.apply_event(event, payload);
    }
    let screen = crate::tui::view::test_support::rows(&crate::tui::view::test_support::snapshot(
        &model, 100, 24,
    ));
    assert!(!screen.join("\n").contains("PLANTED"), "{screen:?}");
    let index = app.inner.state_dir(folder).join("sessions.json");
    assert!(!index.exists());
}
