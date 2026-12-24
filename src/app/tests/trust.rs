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
