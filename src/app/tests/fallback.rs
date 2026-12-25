//! `models.fallback` (ADR-0027). The scenarios named after the invariants of the
//! design model (`noDoubleRun`, `planNeverBuild`, `noRunAfterStop`,
//! `backToPrimary`) must keep holding.

use super::*;
use crate::testharness::FakeFailure;

const RATE_LIMIT: &str = "status: 429 Too Many Requests: Rate limit reached for requests";
const BAD_REQUEST: &str = "status: 400 Bad Request: Unsupported parameter";
const HELD: &str = "No tokens/providers left: no usable provider right now. Details: \
                    OpenRouter: status: 429 Too Many Requests (runtime-error, 2s ago)";
const CONFIG: &str = "models:\n  fallback: [second, third]\n";

struct Fixture {
    fake: FakeHarness,
    sink: Arc<Recorder>,
    app: Arc<EhtApp>,
    workspace: tempfile::TempDir,
    session: Session,
}

/// A Session on the model `first`, or with none of its own.
fn fixture_on(config: &str, model: Option<&str>) -> Fixture {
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
    if let Some(model) = model {
        app.set_model(&session.id, model).unwrap();
    }
    lock(&fake.state).models_set.clear();
    Fixture {
        fake,
        sink,
        app,
        workspace,
        session,
    }
}

fn fixture() -> Fixture {
    fixture_on(CONFIG, Some("first"))
}

impl Fixture {
    fn fail(&self, model: &str, message: &str, partial: bool) {
        lock(&self.fake.state)
            .failures
            .entry(model.to_string())
            .or_default()
            .push_back(FakeFailure {
                message: message.to_string(),
                partial,
                tool: false,
                unaccepted: false,
            });
    }

    /// (model, content) of every message the runtime received.
    fn messages(&self) -> Vec<(String, String)> {
        lock(&self.fake.state)
            .messages
            .iter()
            .map(|(model, content, _)| (model.clone(), content.clone()))
            .collect()
    }

    fn models_sent(&self) -> Vec<String> {
        self.messages()
            .into_iter()
            .map(|(model, _)| model)
            .collect()
    }

    fn status(&self) -> SessionStatus {
        self.app.list_sessions()[0].status
    }

    fn texts(&self, flag: &str) -> Vec<String> {
        self.sink
            .payloads("stream")
            .iter()
            .filter(|payload| payload[flag] == true)
            .filter_map(|payload| payload["text"].as_str().map(str::to_string))
            .collect()
    }

    /// Send `text` and wait until the turn is over.
    fn run(&self, text: &str) {
        self.app.send_prompt(&self.session.id, text).unwrap();
        wait_until(|| self.status() != SessionStatus::Running);
    }

    fn question(&self, count: usize) -> Value {
        wait_until(|| self.sink.payloads("tool.question").len() >= count);
        self.sink.payloads("tool.question")[count - 1].clone()
    }

    fn answer(&self, question: &Value, answer: &str) {
        self.app
            .answer_question(question["requestId"].as_str().unwrap(), answer)
            .unwrap();
    }
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(model, content)| ((*model).to_string(), (*content).to_string()))
        .collect()
}

#[test]
fn a_failure_another_model_can_fix_continues_on_the_next_one() {
    for message in [
        RATE_LIMIT,
        "usage limit reached",
        "status: 529 Overloaded",
        "status: 503 service unavailable",
        "error sending request: Connection reset by peer",
        "status: 404 Not Found: model_not_found",
        BAD_REQUEST,
    ] {
        let f = fixture();
        f.fail("first", message, false);
        f.run("hello");
        // The prompt is in the transcript, so it is not sent a second time.
        assert_eq!(
            f.messages(),
            pairs(&[("first", "hello"), ("second", "")]),
            "{message}"
        );
        assert_eq!(f.status(), SessionStatus::Idle, "{message}");
        assert_eq!(f.texts("error"), Vec::<String>::new(), "{message}");
        let notices = f.texts("notice");
        assert!(
            notices.len() == 1 && notices[0].contains("Switching to second"),
            "{notices:?}"
        );
        f.app.shutdown();
    }
}

#[test]
fn other_failures_do_not_switch() {
    for message in [
        "status: 401 Unauthorized: authentication failed",
        "status: 403 Forbidden",
        "Context limit exceeded after 3 compaction retries",
        "something went wrong",
    ] {
        let f = fixture();
        f.fail("first", message, false);
        f.run("hello");
        assert_eq!(f.models_sent(), ["first"], "{message}");
        assert_eq!(f.status(), SessionStatus::Error, "{message}");
        let errors = f.texts("error");
        assert!(errors[0].contains(message), "{errors:?}");
        assert_eq!(
            errors[0].starts_with("Run `eht login"),
            message.starts_with("status: 40"),
            "{errors:?}"
        );
        f.app.shutdown();
    }
}

#[test]
fn without_a_fallback_list_a_failure_ends_the_turn() {
    let f = fixture_on("models:\n  fallback: []\n", Some("first"));
    f.fail("first", RATE_LIMIT, false);
    f.run("hello");
    assert_eq!(f.models_sent(), ["first"]);
    assert_eq!(f.status(), SessionStatus::Error);
    assert_eq!(f.texts("notice"), Vec::<String>::new());
    f.app.shutdown();
}

#[test]
fn a_refused_model_name_is_passed_over_before_anything_is_sent() {
    let f = fixture();
    lock(&f.fake.state).refused_models = vec!["first".into()];
    f.run("hello");
    assert_eq!(f.messages(), pairs(&[("second", "hello")]));
    f.app.shutdown();
}

/// `noDoubleRun`: after output, only the user continues — every time, also when
/// the attempt the user allowed fails without doing anything.
#[test]
fn after_output_the_user_decides_each_switch() {
    let f = fixture();
    f.fail("first", RATE_LIMIT, true);
    f.fail("second", RATE_LIMIT, false);
    f.app.send_prompt(&f.session.id, "hello").unwrap();

    let question = f.question(1);
    assert_eq!(
        question["options"],
        json!(["Continue with second", "Stop here"])
    );
    assert_eq!(f.models_sent(), ["first"]);
    f.answer(&question, "Continue with second");

    let question = f.question(2);
    assert_eq!(
        question["options"],
        json!(["Continue with third", "Stop here"])
    );
    f.answer(&question, "Stop here");
    wait_until(|| f.status() == SessionStatus::Idle);
    assert_eq!(f.messages(), pairs(&[("first", "hello"), ("second", "")]));
    assert!(f.texts("error")[0].contains("429"));
    f.app.shutdown();
}

/// `noRunAfterStop`: an interrupt at the question or in a backoff ends it.
#[test]
fn nothing_runs_after_an_interrupt() {
    let f = fixture();
    f.fail("first", RATE_LIMIT, true);
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    f.question(1);
    f.app.interrupt(&f.session.id).unwrap();
    wait_until(|| f.status() == SessionStatus::Idle);
    assert_eq!(f.models_sent(), ["first"]);
    f.app.shutdown();

    let f = fixture_on("models:\n  fallback: [second]\n", Some("first"));
    f.fail("first", RATE_LIMIT, false);
    f.fail("second", "status: 503 retry-after: 30", false);
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    wait_until(|| f.texts("notice").iter().any(|n| n.contains("Retrying")));
    f.app.interrupt(&f.session.id).unwrap();
    wait_until(|| f.status() == SessionStatus::Idle);
    assert_eq!(f.models_sent(), ["first", "second"]);
    f.app.shutdown();
}

#[test]
fn an_input_typed_during_a_backoff_becomes_the_next_request() {
    let f = fixture_on("models:\n  fallback: [second]\n", Some("first"));
    f.fail("first", RATE_LIMIT, false);
    f.fail("second", "status: 503 retry-after: 30", false);
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    wait_until(|| f.texts("notice").iter().any(|n| n.contains("Retrying")));
    f.app
        .accept_input(&f.session.id, "in-1".into(), "never mind".into());
    f.app.deliver_inputs(&f.session.id).unwrap();
    wait_until(|| f.messages().len() == 3 && f.status() == SessionStatus::Idle);
    assert_eq!(f.messages()[2].1, "never mind");
    f.app.shutdown();
}

/// `planNeverBuild`: the turn keeps its Plan Mode, whatever the toggle says now.
#[test]
fn every_attempt_of_a_plan_turn_is_read_only() {
    let f = fixture();
    f.app.set_plan_mode(&f.session.id, true).unwrap();
    f.fail("first", RATE_LIMIT, true);
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    let question = f.question(1);
    f.app.set_plan_mode(&f.session.id, false).unwrap();
    f.answer(&question, "Continue with second");
    wait_until(|| f.status() == SessionStatus::Idle);

    let messages = lock(&f.fake.state).messages.clone();
    assert_eq!(messages.len(), 2);
    for (model, _, disabled) in messages {
        assert!(disabled.iter().any(|name| name == "write"), "{model}");
    }
    f.app.shutdown();
}

/// `backToPrimary`, and a resting model is passed over.
#[test]
fn the_next_request_starts_on_the_first_model_unless_it_rests() {
    let f = fixture();
    // A refused request says nothing about the model: it does not rest.
    f.fail("first", BAD_REQUEST, false);
    f.run("one");
    f.run("two");
    assert_eq!(f.models_sent(), ["first", "second", "first"]);

    f.fail("first", RATE_LIMIT, false);
    f.run("three");
    f.run("four");
    assert_eq!(f.models_sent()[3..], ["first", "second", "second"]);
    let notices = f.texts("notice");
    assert!(
        notices
            .last()
            .unwrap()
            .contains("first is resting (30 min left)"),
        "{notices:?}"
    );
    f.app.shutdown();
}

#[test]
fn a_session_without_a_model_returns_to_the_runtime_model() {
    let f = fixture_on(CONFIG, None);
    // Nothing sets a model before the first switch.
    f.fail("", BAD_REQUEST, false);
    f.run("one");
    f.run("two");
    // `gpt-4.1-mini` is what the fake runtime reports as its own.
    assert_eq!(f.models_sent(), ["", "second", "gpt-4.1-mini"]);
    f.app.shutdown();
}

/// What jcode skips is reported in one line, does not rest, and ends with what
/// to do when nothing is left.
#[test]
fn models_jcode_holds_are_skipped_in_one_line() {
    let f = fixture();
    f.fail("first", RATE_LIMIT, false);
    f.fail("second", HELD, false);
    f.run("one");
    assert_eq!(f.models_sent(), ["first", "second", "third"]);
    let notices = f.texts("notice");
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices[1].contains("Skipped second"), "{notices:?}");
    // `second` was not sent to, so it is tried again.
    f.run("two");
    assert_eq!(f.models_sent()[3..], ["second"]);
    f.app.shutdown();

    let f = fixture();
    f.fail("first", RATE_LIMIT, false);
    f.fail("second", HELD, false);
    f.fail("third", HELD, false);
    f.run("one");
    assert_eq!(f.status(), SessionStatus::Error);
    let errors = f.texts("error");
    assert!(
        errors[0].contains("Skipped second, third")
            && errors[0].contains("another provider")
            && errors[0].contains("about 5 min"),
        "{errors:?}"
    );
    f.app.shutdown();
}

#[test]
fn nothing_is_sent_while_every_model_rests() {
    let f = fixture();
    for model in ["first", "second", "third"] {
        f.fail(model, "status: 404 Not Found: model_not_found", false);
    }
    f.run("one");
    f.run("two");
    assert_eq!(f.models_sent(), ["first", "second", "third"]);
    let last = f.texts("error").pop().unwrap();
    assert!(
        last.contains("first (30 min)") && last.contains("third (30 min)"),
        "{last}"
    );
    f.app.shutdown();
}

#[test]
fn a_config_change_during_a_request_leaves_its_candidates() {
    let f = fixture();
    f.fail("first", RATE_LIMIT, true);
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    let question = f.question(1);
    std::fs::write(
        f.workspace.path().join(".eht/config.yaml"),
        "models:\n  fallback: [other]\n",
    )
    .unwrap();
    f.answer(&question, "Continue with second");
    wait_until(|| f.status() == SessionStatus::Idle);
    assert_eq!(f.models_sent(), ["first", "second"]);
    f.app.shutdown();
}

#[test]
fn a_question_the_failed_turn_left_open_does_not_block_asking_to_continue() {
    let f = fixture();
    *lock(&f.app.inner.question_wait) = std::time::Duration::from_millis(20);
    f.app.send_prompt(&f.session.id, "hold").unwrap();
    wait_until(|| f.models_sent().len() == 1);
    f.fake.ask_question("first?");
    f.question(1);
    f.fake.fail_with(RATE_LIMIT);
    let asked = f.question(2);
    assert!(
        asked.to_string().contains("Continue with second"),
        "{asked}"
    );
    f.answer(&asked, "Continue with second");
    // The fake daemon holds the prompt again.
    wait_until(|| f.models_sent().len() == 2);
    f.fake.finish();
    wait_until(|| f.status() == SessionStatus::Idle);
    assert_eq!(f.models_sent(), ["first", "second"]);
    assert!(lock(&f.app.inner.pending).is_empty());
    f.app.shutdown();
}

/// ADR-0030: a skill call that another model takes over keeps its body.
#[test]
fn a_resent_skill_call_carries_the_reminder_again() {
    let f = fixture();
    let skill = f.workspace.path().join("SKILL.md");
    std::fs::write(
        &skill,
        "---\nname: review\ndescription: d\n---\nRead the diff.\n",
    )
    .unwrap();
    lock(&f.fake.state).skills.push((
        "review".to_string(),
        "d".to_string(),
        skill.display().to_string(),
    ));
    f.fail("first", RATE_LIMIT, false);
    lock(&f.fake.state).failures.get_mut("first").unwrap()[0].unaccepted = true;
    // As the composer sends it.
    f.app
        .accept_input(&f.session.id, "call".to_string(), "/review now".to_string());
    f.app.deliver_inputs(&f.session.id).unwrap();
    wait_until(|| f.status() != SessionStatus::Running);

    assert_eq!(
        f.messages(),
        pairs(&[("first", "/review now"), ("second", "/review now")])
    );
    let reminders = lock(&f.fake.state).reminders.clone();
    assert!(reminders[0].as_ref().unwrap().ends_with("Read the diff."));
    assert_eq!(reminders[0], reminders[1]);
    f.app.shutdown();
}
