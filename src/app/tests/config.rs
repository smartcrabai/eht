//! A config file that cannot be read stops the next request and keeps the
//! gates of the turn that is already running.

use super::*;

const BROKEN: &str = "hooks:\n  pre_tool: ./gate.sh\n  oops: 1\n";

fn write_config(workspace: &std::path::Path, body: &str) {
    std::fs::create_dir_all(workspace.join(".eht")).unwrap();
    std::fs::write(workspace.join(".eht/config.yaml"), body).unwrap();
    crate::trust::trust_for_tests(workspace);
}

struct Fixture {
    fake: FakeHarness,
    sink: Arc<Recorder>,
    app: EhtApp,
    workspace: tempfile::TempDir,
    session: Session,
}

fn fixture(config: &str) -> Fixture {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app =
        EhtApp::new_for_tests_with_client(Arc::clone(&sink) as Arc<dyn EventSink>, fake.client());
    let workspace = tempfile::tempdir().unwrap();
    write_config(workspace.path(), config);
    let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
    Fixture {
        fake,
        sink,
        app,
        workspace,
        session,
    }
}

impl Fixture {
    fn assert_names_the_file(&self, message: &str) {
        let path = self.workspace.path().join(".eht/config.yaml");
        assert!(
            message.contains(&path.display().to_string()) && message.contains("line "),
            "{message}"
        );
    }

    fn prompts_sent(&self) -> usize {
        lock(&self.fake.state).sent_sessions.len()
    }

    fn wait_idle(&self) {
        wait_until(|| self.app.list_sessions()[0].status == SessionStatus::Idle);
    }
}

#[test]
fn a_turn_is_refused_until_the_file_is_fixed() {
    let f = fixture(BROKEN);
    let error = f.app.send_prompt(&f.session.id, "hello").unwrap_err();
    f.assert_names_the_file(&format!("{error:#}"));
    assert_eq!(f.app.list_sessions()[0].status, SessionStatus::Idle);
    assert_eq!(f.prompts_sent(), 0);

    // No restart: the same Session takes the prompt once the file is saved.
    write_config(f.workspace.path(), "");
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    f.wait_idle();
    assert_eq!(f.prompts_sent(), 1);
    f.app.shutdown();
}

#[test]
fn a_refused_input_goes_back_to_the_composer() {
    let f = fixture(BROKEN);
    f.app
        .accept_input(&f.session.id, "in-1".into(), "keep me".into());
    let error = f.app.deliver_inputs(&f.session.id).unwrap_err();
    f.assert_names_the_file(&format!("{error:#}"));
    assert_eq!(
        f.sink.payloads("input.returned"),
        vec![json!({"sessionId": f.session.id, "ids": ["in-1"]})]
    );
    assert_eq!(f.prompts_sent(), 0);
    f.app.shutdown();
}

#[test]
fn plangoal_planning_is_refused() {
    let f = fixture("modes:\n  default: plangoal\n  oops: 1\n");
    f.assert_names_the_file(&format!("{:#}", f.app.mode_of(&f.session.id).unwrap_err()));
    let error = f.app.send_prompt(&f.session.id, "build x").unwrap_err();
    f.assert_names_the_file(&format!("{error:#}"));
    assert_eq!(f.prompts_sent(), 0);
    f.app.shutdown();
}

#[test]
fn creating_a_session_is_refused() {
    let f = fixture(BROKEN);
    let error = f
        .app
        .create_native_session(AUTO_PROVIDER, &f.workspace.path().to_string_lossy())
        .unwrap_err();
    f.assert_names_the_file(&format!("{error:#}"));
    assert_eq!(f.app.list_sessions().len(), 1);

    // With no Session to hold it, the whole error is still on the screen.
    let mut model = crate::tui::model::Model::new("/w".into(), VisibilitySettings::default());
    model.command_diagnostic(format!("{error:#}"));
    // The path in front of it differs by OS, so the phrase may wrap anywhere.
    let mut screen = screen_rows(&render_turn(&model, 60, 24)).concat();
    screen.retain(|c| !c.is_whitespace());
    assert!(screen.contains("unknownfield`oops`"), "{screen}");
    f.app.shutdown();
}

#[test]
fn resuming_keeps_the_transcript_and_shows_the_error() {
    let f = fixture(BROKEN);
    f.app.resume_session(&f.session.id).unwrap();
    assert_eq!(f.sink.payloads("history").len(), 1);
    let shown = f.sink.payloads("stream");
    let message = shown
        .iter()
        .find(|p| p["error"] == true)
        .and_then(|p| p["text"].as_str())
        .unwrap_or_else(|| panic!("no error shown: {shown:?}"));
    f.assert_names_the_file(message);
    f.app.shutdown();
}

#[test]
fn a_skill_run_does_not_start_and_leaves_nothing_behind() {
    let f = fixture(BROKEN);
    let error = f
        .app
        .start_skill_run(&f.session.id, "gated work")
        .unwrap_err();
    f.assert_names_the_file(&format!("{error:#}"));
    assert_eq!(f.prompts_sent(), 0);

    write_config(f.workspace.path(), "");
    f.app.start_skill_run(&f.session.id, "gated work").unwrap();
    f.wait_idle();
    f.app.shutdown();
}

#[test]
fn resuming_a_skill_run_is_refused() {
    let f = fixture(BROKEN);
    crate::skill_state::SkillStore::activate(
        &f.app.inner.state_dir(f.workspace.path()),
        &f.session.id,
        &crate::skill_state::coding_spec(),
        &json!({"goal": "g"}),
    )
    .unwrap();
    let error = f.app.resume_skill_run(&f.session.id).unwrap_err();
    f.assert_names_the_file(&format!("{error:#}"));
    assert_eq!(f.prompts_sent(), 0);
    f.app.shutdown();
}

#[test]
fn subagent_and_spec_tools_report_the_error() {
    let f = fixture(BROKEN);
    let error =
        (f.app.tool("eht_subagent", &f.session.id).handler)(json!({"task": "t"})).unwrap_err();
    f.assert_names_the_file(&error);
    let error = f
        .app
        .inner
        .present_spec(
            &f.session.id,
            &crate::spec_review::SpecInput {
                language: crate::spec_review::SpecLanguage::Quint,
                source: String::new(),
                summary: String::new(),
            },
        )
        .unwrap_err();
    f.assert_names_the_file(&error);
    assert_eq!(f.prompts_sent(), 0);
    f.app.shutdown();
}

#[test]
fn a_workflow_is_not_rerun() {
    let f = fixture(BROKEN);
    let run = crate::workflow::WorkflowRun::new(
        "stopped-run".into(),
        "t".into(),
        "export const meta = {\"name\":\"t\"}\nreturn await agent('child task');".into(),
        json!({}),
        f.workspace.path().to_path_buf(),
        f.session.id.clone(),
    );
    run.set_status(crate::workflow::WorkflowRunStatus::Stopped);
    lock(&f.app.inner.workflows).insert(run.id.clone(), Arc::clone(&run));
    let error = f.app.workflow_toggle_pause(&run.id).unwrap_err();
    f.assert_names_the_file(&error);
    assert_eq!(run.status(), crate::workflow::WorkflowRunStatus::Stopped);
    assert_eq!(f.prompts_sent(), 0);
    f.app.shutdown();
}

#[test]
fn the_finish_gate_does_not_pass_on_an_unreadable_config() {
    let f = fixture("modes:\n  finish: ['false']\n  oops: 1\n");
    let feedback = finish_gate_failure(&f.app.inner, &f.session.id).unwrap();
    f.assert_names_the_file(&feedback);
    f.app.shutdown();
}

#[test]
fn the_finish_gate_does_not_pass_when_its_command_cannot_run() {
    // A NUL byte makes the spawn itself fail.
    let f = fixture("modes:\n  finish: [\"true\\0\"]\n");
    let feedback = finish_gate_failure(&f.app.inner, &f.session.id).unwrap();
    assert!(feedback.contains("could not run"), "{feedback}");
    f.app.shutdown();
}

#[cfg(unix)]
#[test]
fn a_running_turn_keeps_the_config_it_started_with() {
    // The first gate call breaks the file in the middle of the turn.
    let f = fixture(
        "hooks:\n  pre_tool: sh gate.sh\nmodes:\n  finish: ['echo finish >> finish.log']\n",
    );
    std::fs::write(
        f.workspace.path().join("gate.sh"),
        "echo gate >> gate.log\necho 'oops: 1' > .eht/config.yaml\n",
    )
    .unwrap();
    f.app.start_skill_run(&f.session.id, "gated work").unwrap();
    wait_until(|| lock(&f.fake.state).skill_prompts >= 2);
    f.wait_idle();
    let lines = |name: &str| {
        std::fs::read_to_string(f.workspace.path().join(name))
            .unwrap_or_default()
            .lines()
            .count()
    };
    assert_eq!(lines("gate.log"), 2, "pre_tool gated both tool calls");
    assert_eq!(lines("finish.log"), 1, "the finish gate ran");

    // The next turn is refused.
    let error = f.app.send_prompt(&f.session.id, "more").unwrap_err();
    f.assert_names_the_file(&format!("{error:#}"));
    f.app.shutdown();
}
