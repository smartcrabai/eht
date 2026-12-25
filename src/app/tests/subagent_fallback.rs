//! `models.subagent_fallback` (ADR-0027): child sessions go by the parent's
//! fallback rules. `tests/formal/subagent.qnt` models them.

use std::collections::HashSet;
use std::sync::atomic::Ordering::Relaxed;

use super::*;
use crate::subagent::{ChildObservation, PARTIAL_PROGRESS};
use crate::testharness::FakeFailure;
use crate::workflow::{WorkflowRun, WorkflowRunStatus};

const RATE_LIMIT: &str = "status: 429 Too Many Requests: Rate limit reached for requests";
const MISSING: &str = "status: 404 Not Found: model_not_found";
const LATER: &str = "status: 503 service unavailable retry-after: 30";
const SOON: &str = "status: 503 service unavailable retry-after: 1";
const HELD: &str = "No tokens/providers left: no usable provider right now. Details: \
                    OpenRouter: status: 429 Too Many Requests (runtime-error, 2s ago)";
/// The parent has no fallback of its own.
const CONFIG: &str = "models:\n  fallback: []\n  subagent: c1\n  subagent_fallback: [c2, c3]\n";
/// One model only, so a failure waits.
const ALONE: &str = "models:\n  subagent: c1\n  subagent_fallback: [c1]\n";
const TASK: &str = "child task";

struct Fixture {
    fake: FakeHarness,
    sink: Arc<Recorder>,
    app: Arc<EhtApp>,
    workspace: tempfile::TempDir,
    session: Session,
}

fn fixture(config: &str) -> Fixture {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app = Arc::new(EhtApp::new_for_tests_with_client(
        Arc::clone(&sink) as Arc<dyn EventSink>,
        fake.client(),
    ));
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
    std::fs::write(workspace.path().join(".eht/config.yaml"), config).unwrap();
    let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
    Fixture {
        fake,
        sink,
        app,
        workspace,
        session,
    }
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(model, content)| ((*model).to_string(), (*content).to_string()))
        .collect()
}

impl Fixture {
    fn fail_after(&self, model: &str, message: &str, partial: bool, tool: bool) {
        lock(&self.fake.state)
            .failures
            .entry(model.to_string())
            .or_default()
            .push_back(FakeFailure {
                message: message.to_string(),
                partial,
                tool,
                unaccepted: false,
            });
    }

    fn fail(&self, model: &str, message: &str) {
        self.fail_after(model, message, false, false);
    }

    /// One `eht_subagent` call.
    fn child(&self) -> Result<String, String> {
        let report = self.app.inner.run_subagent_task(&self.session.id, TASK)?;
        Ok(report["report"].as_str().unwrap().to_string())
    }

    /// (model, content) of every message the runtime received.
    fn messages(&self) -> Vec<(String, String)> {
        lock(&self.fake.state)
            .messages
            .iter()
            .map(|(model, content, _)| (model.clone(), content.clone()))
            .collect()
    }

    fn notices(&self) -> Vec<String> {
        self.sink
            .payloads("stream")
            .iter()
            .filter(|payload| payload["notice"] == true)
            .filter_map(|payload| payload["text"].as_str().map(str::to_string))
            .collect()
    }

    fn waiting_to_retry(&self) {
        wait_until(|| self.notices().iter().any(|n| n.contains("Retrying")));
    }

    fn workflow(&self, script: &str) -> Arc<WorkflowRun> {
        let script = format!("export const meta = {{\"name\":\"t\"}}\n{script}");
        let run = WorkflowRun::new(
            "run".to_string(),
            "t".to_string(),
            script,
            json!({}),
            self.session.workspace.path.clone(),
            self.session.id.clone(),
        );
        lock(&self.app.inner.workflows).insert(run.id.clone(), Arc::clone(&run));
        run
    }

    fn execute(&self, run: &Arc<WorkflowRun>) -> std::thread::JoinHandle<Value> {
        let inner = Arc::clone(&self.app.inner);
        let run = Arc::clone(run);
        let config = inner.load_config(&run.workspace).unwrap();
        std::thread::spawn(move || {
            let (_, meta) = crate::workflow::validate_script(&run.script).unwrap();
            inner
                .execute_workflow(&run, &meta, Arc::new(|| false), &config)
                .unwrap()
        })
    }
}

#[test]
fn the_list_is_the_childs_own_else_the_parents() {
    let load = |user: &str, workspace: &str| {
        let dirs = [user, workspace].map(|body| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.yaml"), body).unwrap();
            dir
        });
        let [user, workspace] =
            dirs.map(|dir| crate::config::load(Some(dir.path()), None).unwrap());
        let config = user.merge(workspace);
        ChildModels::list(&config)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    let parent = "models:\n  fallback: [p:low]\n";
    let own = "models:\n  fallback: [p]\n  subagent_fallback: [a:high, b]\n";
    let never = "models:\n  fallback: [p]\n  subagent_fallback: []\n";
    assert_eq!(load(parent, "{}"), ["p:low"]);
    assert_eq!(load(own, "{}"), ["a:high", "b"]);
    assert_eq!(load(never, "{}"), Vec::<String>::new());
    // A workspace value replaces the user value.
    assert_eq!(load(own, never), Vec::<String>::new());
    assert_eq!(load(never, own), ["a:high", "b"]);
    assert_eq!(load(own, parent), ["a:high", "b"]);
}

#[test]
fn a_child_switches_while_its_parent_does_not() {
    let f = fixture(CONFIG);
    f.fail("c1", RATE_LIMIT);
    assert_eq!(f.child().unwrap(), "planned");
    assert_eq!(f.messages(), pairs(&[("c1", TASK), ("c2", "")]));
    let notices = f.notices();
    assert!(
        notices.len() == 1
            && notices[0].starts_with("Subagent: c1: Rate limit")
            && notices[0].contains("Switching to c2"),
        "{notices:?}"
    );

    // The parent's own list is empty.
    f.app.set_model(&f.session.id, "parent").unwrap();
    f.fail("parent", RATE_LIMIT);
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    wait_until(|| f.app.list_sessions()[0].status == SessionStatus::Error);
    assert_eq!(f.messages().len(), 3);
    f.app.shutdown();
}

#[test]
fn without_a_list_of_its_own_a_child_uses_the_parents() {
    let f = fixture("models:\n  fallback: [second]\n  subagent: c1\n");
    f.fail("c1", RATE_LIMIT);
    f.child().unwrap();
    assert_eq!(f.messages(), pairs(&[("c1", TASK), ("second", "")]));
    f.app.shutdown();

    let f = fixture("models:\n  fallback: [second]\n  subagent: c1\n  subagent_fallback: []\n");
    f.fail("c1", RATE_LIMIT);
    let error = f.child().unwrap_err();
    assert!(error.contains("cancelled"), "{error}");
    assert_eq!(f.messages(), pairs(&[("c1", TASK)]));
    assert_eq!(f.notices(), Vec::<String>::new());
    f.app.shutdown();
}

#[test]
fn a_child_that_ran_a_tool_or_wrote_text_is_asked_to_go_on() {
    for (partial, tool) in [(true, false), (false, true)] {
        let f = fixture(CONFIG);
        f.fail_after("c1", RATE_LIMIT, partial, tool);
        let report = f.child().unwrap();
        // The same session, and the task only once. Nobody is asked.
        assert_eq!(f.messages(), pairs(&[("c1", TASK), ("c2", "")]));
        let sessions = lock(&f.fake.state).message_sessions.clone();
        assert_eq!(sessions[0], sessions[1]);
        assert_eq!(f.sink.payloads("tool.question"), Vec::<Value>::new());
        let expected = if partial {
            "partial\n\nplanned"
        } else {
            "planned"
        };
        assert_eq!(report, expected);
        f.app.shutdown();
    }
}

#[test]
fn what_stops_the_parent_from_switching_stops_a_child() {
    for message in [
        "status: 401 Unauthorized: authentication failed",
        "status: 403 Forbidden",
        "tool bash: permission denied",
        "Context limit exceeded after 3 compaction retries",
        "something went wrong",
    ] {
        let f = fixture(CONFIG);
        f.fail("c1", message);
        let error = f.child().unwrap_err();
        assert!(error.contains(message), "{error}");
        assert!(!error.contains(PARTIAL_PROGRESS), "{error}");
        assert_eq!(f.messages(), pairs(&[("c1", TASK)]), "{message}");

        f.fail_after("c1", message, true, true);
        let error = f.child().unwrap_err();
        assert!(
            error.starts_with(PARTIAL_PROGRESS) && error.ends_with("Partial report:\npartial"),
            "{error}"
        );
        assert_eq!(f.messages().len(), 2, "{message}");
        f.app.shutdown();
    }
}

#[test]
fn when_every_candidate_fails_the_parent_learns_how_far_the_child_got() {
    let f = fixture(CONFIG);
    f.fail_after("c1", MISSING, true, true);
    f.fail("c2", MISSING);
    f.fail("c3", MISSING);
    let error = f.child().unwrap_err();
    assert!(
        error.starts_with(PARTIAL_PROGRESS)
            && error.contains(MISSING)
            && error.ends_with("Partial report:\npartial"),
        "{error}"
    );
    assert_eq!(f.messages(), pairs(&[("c1", TASK), ("c2", ""), ("c3", "")]));
    // All rest now, so the next child sends nothing.
    let error = f.child().unwrap_err();
    assert!(error.contains("Every model is resting"), "{error}");
    assert_eq!(f.messages().len(), 3);
    f.app.shutdown();
}

#[test]
fn a_model_jcode_holds_is_passed_over() {
    let f = fixture(CONFIG);
    f.fail("c1", RATE_LIMIT);
    f.fail("c2", HELD);
    f.child().unwrap();
    assert_eq!(f.messages(), pairs(&[("c1", TASK), ("c2", ""), ("c3", "")]));
    let notices = f.notices();
    assert_eq!(
        notices.last().unwrap(),
        "Subagent: Now using c3. Skipped c2: jcode is holding their provider after the failure."
    );
    // `c2` was not sent to, so it does not rest.
    f.child().unwrap();
    assert_eq!(f.messages()[3..], pairs(&[("c2", TASK)]));
    f.app.shutdown();
}

#[test]
fn advice_names_the_list_the_child_uses() {
    for (config, key) in [
        (CONFIG, "models.subagent_fallback"),
        (
            "models:\n  subagent: c1\n  fallback: [c2, c3]\n",
            "models.fallback",
        ),
    ] {
        let f = fixture(config);
        f.fail("c1", RATE_LIMIT);
        f.fail("c2", HELD);
        f.fail("c3", HELD);
        let error = f.child().unwrap_err();
        let advice = format!("another provider to {key},");
        assert!(error.contains(&advice), "{error}");
        f.app.shutdown();
    }
}

#[test]
fn concurrent_children_skip_a_model_that_failed() {
    let f = fixture(CONFIG);
    f.fail("c1", RATE_LIMIT);
    f.fail("c1", RATE_LIMIT);
    std::thread::scope(|scope| {
        let children = [scope.spawn(|| f.child()), scope.spawn(|| f.child())];
        for child in children {
            child.join().unwrap().unwrap();
        }
    });
    let before = f.messages().len();
    f.child().unwrap();
    assert_eq!(f.messages()[before..], pairs(&[("c2", TASK)]));
    // However the two raced, each got its task once.
    let sessions = lock(&f.fake.state).message_sessions.clone();
    let tasks: Vec<_> = sessions
        .iter()
        .zip(f.messages())
        .filter(|(_, (_, content))| content == TASK)
        .map(|(session, _)| session)
        .collect();
    assert_eq!(tasks.len(), 3);
    assert_eq!(tasks.iter().collect::<HashSet<_>>().len(), 3);
    f.app.shutdown();
}

#[test]
fn a_child_that_waits_gives_up_on_a_model_another_request_left() {
    let f = fixture(ALONE);
    f.fail("c1", SOON);
    let error = std::thread::scope(|scope| {
        let child = scope.spawn(|| f.child());
        f.waiting_to_retry();
        // What another child or the parent does when it gives up on `c1`.
        f.app.inner.cooldowns.start("c1");
        child.join().unwrap().unwrap_err()
    });
    assert!(error.contains("c1 is resting"), "{error}");
    assert_eq!(f.messages().len(), 1);
    f.app.shutdown();
}

#[test]
fn parent_and_child_share_the_cooldown() {
    let f = fixture("models:\n  fallback: [second]\n  subagent: first\n");
    f.app.set_model(&f.session.id, "first").unwrap();
    // The child hits the limit: the parent's next request starts past it.
    f.fail("first", RATE_LIMIT);
    f.child().unwrap();
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    wait_until(|| f.app.list_sessions()[0].status == SessionStatus::Idle);
    assert_eq!(f.messages()[2..], pairs(&[("second", "hello")]));
    // And the parent's limit holds for the next child.
    f.child().unwrap();
    assert_eq!(f.messages()[3..], pairs(&[("second", TASK)]));
    f.app.shutdown();
}

#[test]
fn every_attempt_takes_the_effort_of_its_own_spec() {
    let f = fixture(
        "models:\n  subagent: c1:high\n  subagent_fallback: [c2, c3:low]\n  \
         reasoning_effort: max\n",
    );
    f.app
        .set_run_options(&f.session.id, false, Some(ReasoningEffort::Xhigh))
        .unwrap();
    f.fail("c1", MISSING);
    f.fail("c2", MISSING);
    f.child().unwrap();
    assert_eq!(lock(&f.fake.state).message_efforts, ["high", "", "low"]);
    assert_eq!(
        lock(&f.fake.state).efforts_set,
        ["high", CLEAR_EFFORT, "low"]
    );
    f.app.shutdown();
}

#[test]
fn a_refused_model_or_effort_goes_to_the_next_candidate() {
    let f = fixture("models:\n  subagent: c1\n  subagent_fallback: [c2:low, c3]\n");
    lock(&f.fake.state).refused_models = vec!["c1".into()];
    lock(&f.fake.state).refused_efforts = vec!["low".into()];
    f.child().unwrap();
    assert_eq!(f.messages(), pairs(&[("c3", TASK)]));
    let notices = f.notices();
    assert!(
        notices[0].contains("c1 cannot be used") && notices[1].contains("c2 cannot be used"),
        "{notices:?}"
    );
    f.app.shutdown();
}

#[test]
fn a_child_on_jcodes_default_falls_back_from_it() {
    let f = fixture("models:\n  subagent_fallback: [c2]\n");
    // Nothing sets a model before the switch.
    f.fail("", RATE_LIMIT);
    f.child().unwrap();
    assert_eq!(f.messages(), pairs(&[("", TASK), ("c2", "")]));
    // `gpt-4.1-mini` is what the fake runtime reports, so that is what rests.
    f.child().unwrap();
    assert_eq!(f.messages()[2..], pairs(&[("c2", TASK)]));
    f.app.shutdown();
}

#[test]
fn an_interrupt_ends_a_child_that_waits() {
    let f = fixture(ALONE);
    f.fail("c1", LATER);
    f.app.send_prompt(&f.session.id, "use a subagent").unwrap();
    f.waiting_to_retry();
    let started = Instant::now();
    f.app.interrupt(&f.session.id).unwrap();
    wait_until(|| f.app.list_sessions()[0].status == SessionStatus::Idle);
    assert!(started.elapsed() < Duration::from_secs(10));
    // The parent's prompt and the child's one attempt.
    assert_eq!(f.messages().len(), 2);
    f.app.shutdown();
}

#[test]
fn the_timeout_covers_every_attempt_and_is_no_reason_to_switch() {
    for tool in [false, true] {
        let f = fixture(CONFIG);
        f.fail_after("c1", LATER, false, tool);
        let config = f.app.inner.load_config(f.workspace.path()).unwrap();
        let client = f.fake.client();
        // One model, so it waits, and longer than the child may run.
        let mut config = config;
        config.models.subagent_fallback = config.models.subagent.clone().map(|spec| vec![spec]);
        let gate = || Ok(());
        let mut models = ChildModels {
            inner: &f.app.inner,
            client: &client,
            config: &config,
            primary: config.models.subagent.clone(),
            task: TASK,
            screen: &f.session.native_ref,
            who: "Subagent",
            gate: &gate,
            state: None,
            effort_sent: false,
        };
        let gave_up = AtomicBool::new(false);
        let outcome = crate::subagent::run_child_session(
            &client,
            None,
            Some("c1"),
            None,
            Some(&mut models),
            TASK,
            false,
            &gate,
            Duration::from_millis(500),
            &|| false,
            &|seen| {
                if seen == ChildObservation::GaveUp {
                    gave_up.store(true, Relaxed);
                }
            },
            &Arc::new(crate::loop_run::Ledger::default()).begin("s", "w", false),
        );
        // A tool already ran: nobody may send the task again.
        assert_eq!(gave_up.load(Relaxed), tool);
        match outcome {
            Ok(outcome) => assert!(outcome.cancelled && !tool),
            Err(error) => assert!(tool && error.starts_with(PARTIAL_PROGRESS), "{error}"),
        }
        assert_eq!(f.messages(), pairs(&[("c1", TASK)]));
        f.app.shutdown();
    }
}

#[test]
fn a_workflow_agent_shows_the_model_it_switched_to() {
    let f = fixture(CONFIG);
    f.fail("c1", RATE_LIMIT);
    let run = f.workflow("return await agent('child task');");
    let result = f.execute(&run).join().unwrap();
    assert_eq!(result["outcome"], "\"planned\"");
    assert_eq!(f.messages(), pairs(&[("c1", TASK), ("c2", "")]));
    let agent = run.view().agents.remove(0);
    assert_eq!(agent.model.as_deref(), Some("c2"));
    assert!(f.notices()[0].starts_with("Workflow agent: c1: Rate limit"));
    f.app.shutdown();
}

#[test]
fn a_workflow_reads_a_structured_answer_after_a_switch() {
    let f = fixture(CONFIG);
    lock(&f.fake.state).continuation_reply = Some("{\"n\": 1}".to_string());
    f.fail_after("c1", RATE_LIMIT, true, false);
    let run = f.workflow("return await agent('child task', {schema: {type: 'object'}});");
    let result = f.execute(&run).join().unwrap();
    assert_eq!(result["outcome"], "\"{\\\"n\\\":1}\"");
    assert_eq!(f.messages().len(), 2);
    f.app.shutdown();
}

#[test]
fn a_workflow_never_reruns_an_agent_that_fallback_gave_up_on() {
    let f = fixture(CONFIG);
    f.fail_after("c1", "usage limit reached", false, true);
    f.fail("c2", MISSING);
    f.fail("c3", MISSING);
    let run = f.workflow("return await agent('child task');");
    let result = f.execute(&run).join().unwrap();
    assert_eq!(result["outcome"], "null");
    let partial = result["partial"][0].as_str().unwrap();
    assert!(partial.starts_with(PARTIAL_PROGRESS), "{partial}");
    assert_eq!(f.messages(), pairs(&[("c1", TASK), ("c2", ""), ("c3", "")]));
    let agent = run.view().agents.remove(0);
    assert_eq!((agent.status.as_str(), agent.attempts), ("failed", 1));
    assert_eq!(run.status(), WorkflowRunStatus::Done);
    f.app.shutdown();
}

#[test]
fn a_workflow_retries_an_agent_that_did_nothing() {
    // No other model fixes this one, and the next attempt goes through.
    let f = fixture(CONFIG);
    f.fail("c1", "something went wrong");
    let run = f.workflow("return await agent('child task');");
    let result = f.execute(&run).join().unwrap();
    assert_eq!(result["outcome"], "\"child report\"");
    assert_eq!(f.messages(), pairs(&[("c1", TASK), ("c1", TASK)]));
    f.app.shutdown();

    // Every model rests: all five retries are spent, and nothing is sent.
    let f = fixture(CONFIG);
    for model in ["c1", "c2", "c3"] {
        f.app.inner.cooldowns.start(model);
    }
    let run = f.workflow("return await agent('child task');");
    let result = f.execute(&run).join().unwrap();
    assert_eq!(result["outcome"], "null");
    assert_eq!(result.get("partial"), None);
    let agent = run.view().agents.remove(0);
    assert_eq!((agent.status.as_str(), agent.attempts), ("failed", 5));
    assert_eq!(f.messages(), pairs(&[]));
    f.app.shutdown();
}

#[test]
fn a_usage_limit_before_any_output_still_pauses_the_workflow() {
    let limit = "usage limit reached retry-after-ms: 1";
    let f = fixture(ALONE);
    // The first attempt and the five retries of the parent's rules.
    for _ in 0..6 {
        f.fail("c1", limit);
    }
    let run = f.workflow("return await agent('child task');");
    let config = f.app.inner.load_config(f.workspace.path()).unwrap();
    let mut context =
        f.app
            .inner
            .workflow_context(&run, f.workspace.path(), &f.session.id, &config);
    context.limits.usage_probe = Duration::from_millis(10);
    let (script, meta) = crate::workflow::validate_script(&run.script).unwrap();
    crate::workflow::run_script(&script, &json!({}), context, &meta, Arc::new(|| false)).unwrap();
    let pauses = f.sink.payloads("workflow.run");
    assert_eq!(pauses.len(), 1, "{pauses:?}");
    assert_eq!(pauses[0]["data"]["usage_limit"], true);
    // `c1` now rests, so what follows the pause sends nothing.
    assert_eq!(f.messages().len(), 6);
    assert_eq!(run.view().agents[0].status, "failed");
    f.app.shutdown();
}

#[test]
fn stop_restart_and_pause_work_while_a_workflow_agent_waits() {
    let script = "return await agent('child task');";

    let f = fixture(ALONE);
    f.fail("c1", LATER);
    let run = f.workflow(script);
    let done = f.execute(&run);
    f.waiting_to_retry();
    f.app.workflow_stop_run(&run.id).unwrap();
    done.join().unwrap();
    assert_eq!(run.status(), WorkflowRunStatus::Stopped);
    assert_eq!(f.messages().len(), 1);
    f.app.shutdown();

    let f = fixture(ALONE);
    f.fail("c1", LATER);
    let run = f.workflow(script);
    let done = f.execute(&run);
    f.waiting_to_retry();
    // `r` is the user's own word: a fresh child gets the task.
    f.app.workflow_restart_agent(&run.id, 0).unwrap();
    assert_eq!(done.join().unwrap()["outcome"], "\"child report\"");
    assert_eq!(f.messages(), pairs(&[("c1", TASK), ("c1", TASK)]));
    f.app.shutdown();

    let f = fixture(ALONE);
    f.fail("c1", SOON);
    let run =
        f.workflow("const a = await agent('child task');\nreturn await agent('second turn');");
    let done = f.execute(&run);
    f.waiting_to_retry();
    f.app.workflow_toggle_pause(&run.id).unwrap();
    // The agent in flight finishes; no other one starts.
    wait_until(|| run.view().agents[0].status == "done");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(f.messages().len(), 2);
    f.app.workflow_toggle_pause(&run.id).unwrap();
    assert_eq!(done.join().unwrap()["outcome"], "\"second\"");
    f.app.shutdown();
}
