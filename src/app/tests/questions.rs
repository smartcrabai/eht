//! Questions that outlast one tool call: the call returns and the model
//! repeats it, or ends its turn without the answer.

use super::steering::Screen;
use super::*;
use crate::testharness::Race;

/// How long a tool call waits in these tests.
const WAIT: Duration = Duration::from_millis(20);

fn impatient(app: &EhtApp) {
    *lock(&app.inner.question_wait) = WAIT;
}

fn asked(h: &Harness) -> Vec<String> {
    let payloads = h.sink.payloads("tool.question").into_iter();
    payloads
        .map(|asked| asked["requestId"].as_str().unwrap().to_string())
        .collect()
}

/// Calls the tool until the user "answers" after the first call returned.
fn call_answer_repeat(h: &Harness, name: &str, input: &Value, answer: &str) -> Value {
    impatient(&h.app);
    let session = h
        .app
        .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
    let config = h.app.inner.load_config(h.workspace.path()).unwrap();
    let tools = build_tools(&h.app.inner, &session.id, &config);
    let tool = tools.into_iter().find(|tool| tool.name == name).unwrap();
    for _ in 0..2 {
        let waiting = (tool.handler)(input.clone()).unwrap().to_string();
        assert!(waiting.contains("has not answered yet"), "{waiting}");
        assert!(waiting.contains(name), "{waiting}");
        assert_eq!(asked(h).len(), 1, "the same question stays open");
    }
    h.app.answer_question(&asked(h)[0], answer).unwrap();
    let result = (tool.handler)(input.clone()).unwrap();
    assert!(lock(&h.app.inner.pending).is_empty());
    result
}

const SCRIPT: &str = "export const meta = {\"name\":\"t\"}\nreturn 'it ran';";

#[test]
fn a_workflow_waits_for_a_slow_approval() {
    let h = harness();
    let result = call_answer_repeat(&h, "eht_workflow", &json!({"script": SCRIPT}), "Yes");
    assert_eq!(result["outcome"], json!("\"it ran\""), "{result}");
}

#[test]
fn a_slow_look_at_the_script_does_not_lose_the_approval() {
    let h = harness();
    let input = json!({"script": SCRIPT});
    let waiting = call_answer_repeat_once_more(&h, &input);
    assert!(waiting.contains("has not answered yet"), "{waiting}");
    assert_eq!(asked(&h).len(), 2);
    h.app.answer_question(&asked(&h)[1], "Yes").unwrap();
    let session = h.app.list_sessions()[0].id.clone();
    let result = (h.app.tool("eht_workflow", &session).handler)(input).unwrap();
    assert_eq!(result["outcome"], json!("\"it ran\""), "{result}");
}

/// "View script" asks again, so the call has a second question to wait for.
fn call_answer_repeat_once_more(h: &Harness, input: &Value) -> String {
    impatient(&h.app);
    let session = h
        .app
        .seed_session(h.workspace.path(), "jc-1", SessionStatus::Running);
    let tool = h.app.tool("eht_workflow", &session.id);
    (tool.handler)(input.clone()).unwrap();
    h.app.answer_question(&asked(h)[0], "View script").unwrap();
    (tool.handler)(input.clone()).unwrap();
    (tool.handler)(input.clone()).unwrap().to_string()
}

#[test]
fn a_plan_waits_for_a_slow_approval() {
    let h = harness();
    let input = json!({
        "title": "Build X",
        "html": "<p>plan</p>",
        "options": ["a1", "a2", "a3", "a4", "a5"],
    });
    let result = call_answer_repeat(&h, "eht_plan", &input, "a2");
    assert_eq!(result["approved"], json!(true), "{result}");
    assert_eq!(result["label"], json!("a2"), "{result}");
    assert_eq!(h.sink.payloads("tool.plan").len(), 1, "one plan card");
}

fn ask_now(screen: &Screen, question: &str) -> Result<Value, String> {
    let session = screen.model.current().unwrap().id.clone();
    let tool = screen.app.tool(tools::EHT_QUESTION_TOOL, &session);
    (tool.handler)(json!({"question": question, "options": ["yes", "no"]}))
}

#[test]
fn a_question_ends_with_its_turn() {
    // The user has answered, but the model did not come back for it.
    for answered in [false, true] {
        let mut screen = Screen::running(FakeHarness::start(), "hold");
        screen.until(|screen| screen.rows().contains("waiting"));
        impatient(&screen.app);
        ask_now(&screen, "first?").unwrap();
        screen.sync();
        assert!(screen.rows().contains("first?"));
        if answered {
            let request = screen.model.questions[0].request_id.clone();
            screen.app.answer_question(&request, "yes").unwrap();
        }
        screen.fake.finish();
        screen.until(Screen::idle);
        assert!(lock(&screen.app.inner.pending).is_empty());
        assert_eq!(screen.model.questions, []);

        screen.enter("hold");
        screen.until(|screen| screen.status(SessionStatus::Running));
        let waiting = ask_now(&screen, "second?").unwrap();
        assert!(waiting.to_string().contains("has not answered yet"));
        screen.sync();
        assert!(screen.rows().contains("second?"));
    }
}

#[test]
fn a_question_ends_with_its_step_of_a_skill_run() {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app = Arc::new(EhtApp::new_for_tests_with_client(
        Arc::clone(&sink) as Arc<dyn EventSink>,
        fake.client(),
    ));
    impatient(&app);
    let workspace = tempfile::tempdir().unwrap();
    let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
    let tool = app.tool(tools::EHT_QUESTION_TOOL, &session.id);
    (tool.handler)(json!({"question": "first?"})).unwrap();
    app.start_skill_run(&session.id, "finish something")
        .unwrap();
    wait_until(|| app.list_sessions()[0].status == SessionStatus::Idle);
    let events = lock(&sink.events).clone();
    let place = |name: &str, done: &str| {
        let mut events = events.iter();
        events.position(|(event, payload)| event == name && payload.to_string().contains(done))
    };
    let withdrawn = place("tool.question.cancelled", "").unwrap();
    let step = place("skill.state", "\"steps\":1").unwrap();
    assert!(withdrawn < step, "before the next step: {events:?}");
}

#[test]
fn a_question_that_comes_after_the_interrupt_is_not_asked() {
    let mut screen = Screen::running(FakeHarness::start(), "hold");
    screen.until(|screen| screen.rows().contains("waiting"));
    lock(&screen.fake.state).race = Some(Race::AskBeforeCancel);
    screen.escape();
    screen.until(Screen::idle);
    assert!(lock(&screen.app.inner.pending).is_empty());
    assert_eq!(screen.model.questions, []);
}

#[test]
fn a_rejected_done_overrides_an_accepted_one_of_the_same_turn() {
    let fake = FakeHarness::start();
    lock(&fake.state).hold_every_turn = true;
    let app = app_on(&fake);
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
    let config = "modes:\n  finish: ['test -e green']\n";
    std::fs::write(workspace.path().join(".eht/config.yaml"), config).unwrap();
    crate::trust::trust_for_tests(workspace.path());
    let green = workspace.path().join("green");
    let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
    app.start_skill_run(&session.id, "finish something")
        .unwrap();
    wait_until(|| lock(&fake.state).delivered.len() == 1);
    let done = || {
        let tool = app.tool("eht_state_update", &session.id);
        (tool.handler)(json!({"state_patch": {}, "status": "done"}))
    };

    std::fs::write(&green, "").unwrap();
    done().unwrap();
    // The model goes on working in the same turn and breaks the tests.
    std::fs::remove_file(&green).unwrap();
    let rejected = done().unwrap_err();
    assert!(rejected.contains("The run is NOT done"), "{rejected}");
    fake.finish();
    wait_until(|| lock(&fake.state).delivered.len() == 2 || lock(&app.inner.runs).is_empty());
    let run = lock(&app.inner.skill_runs)[&session.id].clone();
    assert_eq!(*lock(&run.phase), RunPhase::Active);

    std::fs::write(&green, "").unwrap();
    done().unwrap();
    fake.finish();
    wait_until(|| lock(&app.inner.runs).is_empty());
    assert_eq!(*lock(&run.phase), RunPhase::Done);
}

const QUINT_SPEC: &str = r#"module light {
  var on: bool
  var diagram: { state: str, via: str }
  action init = all { on' = false, diagram' = { state: "off", via: "init" } }
  action step = all { on' = not(on), diagram' = { state: "switched", via: "step" } }
  run lightTest = init.then(step)
}
"#;

#[test]
fn a_spec_waits_for_a_slow_approval() {
    if !crate::spec_review::quint_tools_available() {
        eprintln!("pinned Quint tools not installed; skipping");
        return;
    }
    let h = harness();
    std::fs::create_dir_all(h.workspace.path().join(".eht")).unwrap();
    let config = "modes:\n  quint: true\n";
    std::fs::write(h.workspace.path().join(".eht/config.yaml"), config).unwrap();
    let input = json!({
        "language": "quint",
        "source": QUINT_SPEC,
        "summary": "a light switch",
    });
    let result = call_answer_repeat(&h, "eht_spec", &input, "Approve");
    assert_eq!(result["approved"], json!(true), "{result}");
    let log = result["log"].as_str().unwrap();
    assert!(log.contains("passing"), "{log}");
    assert_eq!(h.sink.payloads("tool.spec").len(), 1, "verified once");
}
