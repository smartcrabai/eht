//! A failing advisor is named on screen once, and never fails the turn.

use super::*;
use crate::testharness::FakeFailure;

const ADVISOR: &str = "advisor-model";
const RATE_LIMIT: &str = "status: 429 Too Many Requests: Rate limit reached for requests";
const LOGIN: &str = "status: 401 Unauthorized: \u{1b}[31msecret-payload\u{1b}[0m";
const RATE_LINE: &str = "Advisor advisor-model failed: rate limit.";

struct Fixture {
    fake: FakeHarness,
    sink: Arc<Recorder>,
    app: Arc<EhtApp>,
    workspace: tempfile::TempDir,
    session: Session,
}

fn fixture() -> Fixture {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app = app_with_sink(&fake, Arc::clone(&sink));
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
    let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
    let fixture = Fixture {
        fake,
        sink,
        app,
        workspace,
        session,
    };
    fixture.advisor(ADVISOR);
    fixture
}

impl Fixture {
    fn advisor(&self, spec: &str) {
        std::fs::write(
            self.workspace.path().join(".eht/config.yaml"),
            format!("models:\n  advisor: {spec}\n"),
        )
        .unwrap();
    }

    fn consult(&self, session: &Session) -> Option<String> {
        self.app.inner.advisor_opinion(
            &session.id,
            self.workspace.path(),
            "sdk-session",
            "the plan",
            "plan",
        )
    }

    /// The next advisor turn ends in `message`.
    fn fail_next(&self, message: &str) {
        lock(&self.fake.state)
            .failures
            .entry(ADVISOR.to_string())
            .or_default()
            .push_back(FakeFailure {
                message: message.to_string(),
                partial: true,
                tool: false,
                unaccepted: false,
            });
    }

    /// Lines on screen, none of which may be an error of the turn.
    fn lines(&self) -> Vec<String> {
        let stream = self.sink.payloads("stream");
        assert!(
            stream.iter().all(|payload| payload["error"] != true),
            "{stream:?}"
        );
        stream
            .iter()
            .filter(|payload| payload["notice"] == true)
            .filter_map(|payload| payload["text"].as_str().map(str::to_string))
            .collect()
    }
}

#[test]
fn a_failure_is_shown_once_and_again_after_a_success() {
    let f = fixture();
    for _ in 0..2 {
        f.fail_next(RATE_LIMIT);
        assert_eq!(f.consult(&f.session), None);
    }
    assert_eq!(f.lines(), [RATE_LINE]);

    assert_eq!(f.consult(&f.session).as_deref(), Some("advisor says fine"));
    assert_eq!(f.lines(), [RATE_LINE]);

    f.fail_next(RATE_LIMIT);
    assert_eq!(f.consult(&f.session), None);
    assert_eq!(f.lines(), [RATE_LINE, RATE_LINE]);
    f.app.shutdown();
}

#[test]
fn another_kind_model_or_session_is_shown_without_the_payload() {
    let f = fixture();
    f.fail_next(RATE_LIMIT);
    f.consult(&f.session);
    f.fail_next(LOGIN);
    f.consult(&f.session);

    lock(&f.fake.state).refused_models = vec!["gone-model".to_string()];
    f.advisor("gone-model:low");
    f.consult(&f.session);
    f.consult(&f.session);

    let other = f
        .app
        .seed_session(f.workspace.path(), "other-session", SessionStatus::Idle);
    f.consult(&other);

    let gone = "Advisor gone-model:low failed: model not available.";
    assert_eq!(
        f.lines(),
        [
            RATE_LINE,
            "Advisor advisor-model failed: authentication.",
            gone,
            gone,
        ]
    );
    f.app.shutdown();
}

#[test]
fn a_failing_advisor_does_not_fail_the_run() {
    let f = fixture();
    f.fail_next(RATE_LIMIT);
    f.app
        .start_skill_run(&f.session.id, "finish something")
        .unwrap();
    wait_until(|| lock(&f.fake.state).skill_prompts >= 2);
    wait_until(|| f.app.list_sessions()[0].status == SessionStatus::Idle);

    assert_eq!(f.lines(), [RATE_LINE]);
    assert_eq!(f.sink.payloads("tool.advisor"), Vec::<Value>::new());
    let run = lock(&f.app.inner.skill_runs)
        .get(&f.session.id)
        .cloned()
        .unwrap();
    assert_eq!(*lock(&run.phase), crate::skill_state::RunPhase::Done);
    assert!(
        lock(&f.fake.state)
            .delivered
            .iter()
            .all(|text| !text.contains("failed: rate limit")),
        "the line is for the user, not the model"
    );
    f.app.shutdown();
}
