//! Which reasoning effort reaches the runtime: the user's `/effort`, else the
//! model spec's, else `models.reasoning_effort`, else the Provider's default.

use super::*;
use crate::testharness::FakeFailure;

const RATE_LIMIT: &str = "status: 429 Too Many Requests: Rate limit reached for requests";

struct Fixture {
    fake: FakeHarness,
    sink: Arc<Recorder>,
    app: Arc<EhtApp>,
    workspace: tempfile::TempDir,
    session: SessionView,
}

/// A Session that EHT creates under `config`, on a runtime that records.
fn fixture(config: &str) -> Fixture {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app = app_with_sink(&fake, Arc::clone(&sink));
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".eht")).unwrap();
    std::fs::write(workspace.path().join(".eht/config.yaml"), config).unwrap();
    let session = app
        .create_native_session(AUTO_PROVIDER, workspace.path().to_str().unwrap())
        .unwrap();
    Fixture {
        fake,
        sink,
        app,
        workspace,
        session,
    }
}

impl Fixture {
    /// Sends a prompt and returns (model, effort) of each message it caused.
    fn turn(&self) -> Vec<(String, String)> {
        let before = lock(&self.fake.state).messages.len();
        send_and_settle(&self.fake, &self.app, &self.session.id);
        self.messages_after(before)
    }

    fn messages_after(&self, before: usize) -> Vec<(String, String)> {
        let state = lock(&self.fake.state);
        state.messages[before..]
            .iter()
            .zip(&state.message_efforts[before..])
            .map(|((model, ..), effort)| (model.clone(), effort.clone()))
            .collect()
    }

    fn model(&self, spec: &str) {
        self.app.set_model(&self.session.id, spec).unwrap();
    }

    fn effort(&self, effort: ReasoningEffort) {
        self.app
            .set_run_options(&self.session.id, false, Some(effort))
            .unwrap();
    }

    fn fail(&self, model: &str) {
        lock(&self.fake.state)
            .failures
            .entry(model.to_string())
            .or_default()
            .push_back(FakeFailure {
                message: RATE_LIMIT.to_string(),
                partial: false,
                tool: false,
                unaccepted: false,
            });
    }

    fn footer_effort(&self) -> Option<ReasoningEffort> {
        let view = self.app.list_sessions().remove(0);
        view.reasoning_effort
            .or(view.model_effort)
            .or(view.config_effort)
    }
}

fn on(model: &str, effort: &str) -> (String, String) {
    (model.to_string(), effort.to_string())
}

#[test]
fn a_new_session_uses_the_spec_then_the_config_then_nothing() {
    for (config, model, effort) in [
        (
            "models:\n  default: a:low\n  reasoning_effort: high\n",
            "a",
            "low",
        ),
        (
            "models:\n  default: a\n  reasoning_effort: high\n",
            "a",
            "high",
        ),
        (
            "models:\n  default: {model: \"a:thinking\", reasoning_effort: max}\n",
            "a:thinking",
            "max",
        ),
    ] {
        let f = fixture(config);
        let chosen = f.app.list_sessions()[0].clone();
        assert_eq!(chosen.model.as_deref(), Some(model), "{config}");
        assert_eq!(chosen.reasoning_effort, None, "{config}");
        assert_eq!(f.footer_effort().map(ReasoningEffort::as_str), Some(effort));
        assert_eq!(f.turn(), [on(model, effort)], "{config}");
        f.app.shutdown();
    }
    let f = fixture("models:\n  default: a\n");
    assert_eq!(f.turn(), [on("a", "")]);
    // Nothing was set, so there is nothing to remove either.
    assert_eq!(lock(&f.fake.state).efforts_set, Vec::<String>::new());
    f.app.shutdown();
}

#[test]
fn the_users_effort_survives_a_model_switch_until_a_suffix() {
    let f = fixture("models:\n  default: a:low\n");
    f.effort(ReasoningEffort::Medium);
    assert_eq!(f.turn(), [on("a", "medium")]);
    f.model("b");
    assert_eq!(f.footer_effort(), Some(ReasoningEffort::Medium));
    assert_eq!(f.turn(), [on("b", "medium")]);
    // A newer explicit choice.
    f.model("c:max");
    assert_eq!(f.app.list_sessions()[0].reasoning_effort, None);
    assert_eq!(f.turn(), [on("c", "max")]);
    // No effort applies any more, so the one EHT set is removed.
    f.model("d");
    assert_eq!(f.footer_effort(), None);
    assert_eq!(f.turn(), [on("d", "")]);
    assert_eq!(lock(&f.fake.state).efforts_set.last().unwrap(), " ");
    // Removed once: the next turn has nothing left to remove.
    let sent = lock(&f.fake.state).efforts_set.len();
    f.turn();
    assert_eq!(lock(&f.fake.state).efforts_set.len(), sent);
    f.app.shutdown();
}

#[test]
fn a_failure_to_remove_an_effort_never_fails_a_turn() {
    // jcode refuses, or the Provider is one the removal is not known to work on.
    for (provider, refuse) in [("Claude", true), ("Gemini", false)] {
        let f = fixture("models:\n  default: a:low\n");
        f.turn();
        f.model("b");
        {
            let mut state = lock(&f.fake.state);
            state.runtime_provider = Some(provider.to_string());
            state.refuse_effort_clear = refuse;
        }
        // The runtime still holds the old one.
        assert_eq!(f.turn(), [on("b", "low")], "{provider}");
        assert_eq!(lock(&f.fake.state).efforts_set, ["low"], "{provider}");
        assert!(f.app.require_session(&f.session.id).unwrap().effort_sent);
        f.app.shutdown();
    }
}

#[test]
fn model_takes_a_spec_and_keeps_listed_routes() {
    let f = fixture("");
    let error = f.app.set_model(&f.session.id, "a1:hgih").unwrap_err();
    assert!(error.to_string().contains("none, minimal"), "{error}");
    assert_eq!(f.app.list_sessions()[0].model, None);
    // A profile whose name and model carry neither digit nor vendor.
    lock(&f.fake.state).routes = serde_json::from_value(json!([{
        "model": "qwen", "provider": "Mine", "api_method": "openai-compatible:box2",
        "available": true, "detail": "",
    }]))
    .unwrap();
    f.model("box2:qwen");
    assert_eq!(f.app.list_sessions()[0].model.as_deref(), Some("box2:qwen"));
    f.app.shutdown();
}

#[test]
fn a_fallback_attempt_takes_the_effort_of_its_own_spec() {
    let f = fixture(
        "models:\n  default: a:high\n  fallback: [\"b:low\", c]\n  reasoning_effort: medium\n",
    );
    f.fail("a");
    f.fail("b");
    assert_eq!(
        f.turn(),
        [on("a", "high"), on("b", "low"), on("c", "medium")]
    );
    f.app.shutdown();
}

#[test]
fn a_fallback_attempt_without_any_effort_removes_the_previous_one() {
    let f = fixture("models:\n  default: a:high\n  fallback: [b]\n");
    f.fail("a");
    assert_eq!(f.turn(), [on("a", "high"), on("b", "")]);
    f.app.shutdown();
}

#[test]
fn the_users_effort_holds_on_every_fallback_model() {
    let f = fixture("models:\n  default: a:high\n  fallback: [\"b:low\"]\n");
    f.effort(ReasoningEffort::Xhigh);
    f.fail("a");
    assert_eq!(f.turn(), [on("a", "xhigh"), on("b", "xhigh")]);
    f.app.shutdown();
}

#[test]
fn a_fallback_model_that_refuses_its_effort_is_skipped() {
    let f = fixture("models:\n  default: a\n  fallback: [\"b:max\", c]\n");
    lock(&f.fake.state).refused_efforts = vec!["max".to_string()];
    f.fail("a");
    assert_eq!(f.turn(), [on("a", ""), on("c", "")]);
    let said = f.sink.payloads("stream");
    assert!(
        said.iter().any(|line| line["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("b cannot be used: "))),
        "{said:?}"
    );
    f.app.shutdown();
}

#[test]
fn a_planning_turn_takes_the_plan_models_effort() {
    let f = fixture("models:\n  default: a:low\n  plan: p:max\nmodes:\n  default: plangoal\n");
    // The planning turn ends waiting on the user, not idle.
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    wait_until(|| !lock(&f.fake.state).messages.is_empty());
    assert_eq!(f.messages_after(0), [on("p", "max")]);
    f.app.interrupt(&f.session.id).unwrap();
    f.app.set_mode(&f.session.id, "interactive").unwrap();
    assert_eq!(f.turn(), [on("a", "low")]);
    f.app.shutdown();
}

#[test]
fn a_session_without_a_model_leaves_the_plan_model_after_planning() {
    let f = fixture("models:\n  plan: p:max\nmodes:\n  default: plangoal\n");
    f.app.send_prompt(&f.session.id, "hello").unwrap();
    wait_until(|| !lock(&f.fake.state).messages.is_empty());
    assert_eq!(f.messages_after(0), [on("p", "max")]);
    f.app.interrupt(&f.session.id).unwrap();
    f.app.set_mode(&f.session.id, "interactive").unwrap();
    // The runtime's model from before, without the plan model's effort.
    assert_eq!(f.turn(), [on("gpt-4.1-mini", "")]);
    f.app.shutdown();
}

#[test]
fn a_subagent_takes_its_specs_effort_and_nothing_else() {
    for (config, expected) in [
        (
            "models:\n  default: a:low\n  subagent: s:minimal\n",
            on("s", "minimal"),
        ),
        ("models:\n  default: a:low\n", on("a", "low")),
        (
            "models:\n  default: a\n  subagent: s\n  reasoning_effort: high\n",
            on("s", ""),
        ),
    ] {
        let f = fixture(config);
        f.effort(ReasoningEffort::Max);
        let before = lock(&f.fake.state).messages.len();
        f.app.inner.run_subagent_task(&f.session.id, "t").unwrap();
        assert_eq!(f.messages_after(before), [expected], "{config}");
        f.app.shutdown();
    }
}

#[test]
fn a_workflow_agent_takes_the_effort_of_the_spec_it_names() {
    let f = fixture("models:\n  subagent: s:low\n  reasoning_effort: high\n");
    let config = f.app.inner.load_config(f.workspace.path()).unwrap();
    let run = crate::workflow::WorkflowRun::new(
        "run".into(),
        "t".into(),
        String::new(),
        json!({}),
        f.workspace.path().to_path_buf(),
        f.session.id.clone(),
    );
    let context = f
        .app
        .inner
        .workflow_context(&run, f.workspace.path(), &f.session.id, &config);
    for (spec, expected) in [
        (Some("w:xhigh"), on("w", "xhigh")),
        (Some("w"), on("w", "")),
        (None, on("s", "low")),
    ] {
        let spec = spec.map(|spec| crate::models::ModelSpec::parse(spec).unwrap());
        let before = lock(&f.fake.state).messages.len();
        (context.run_agent)(
            "task",
            spec.as_ref(),
            Duration::from_secs(30),
            &|| false,
            &|_| {},
        )
        .unwrap();
        assert_eq!(f.messages_after(before), [expected]);
    }
    f.app.shutdown();
}

#[test]
fn children_without_a_model_of_their_own_run_on_the_chosen_one() {
    let f = fixture("");
    let config = f.app.inner.load_config(f.workspace.path()).unwrap();
    let run = crate::workflow::WorkflowRun::new(
        "run".into(),
        "t".into(),
        String::new(),
        json!({}),
        f.workspace.path().to_path_buf(),
        f.session.id.clone(),
    );
    let context = f
        .app
        .inner
        .workflow_context(&run, f.workspace.path(), &f.session.id, &config);
    // Chosen after the run started, and then changed.
    for chosen in ["chosen", "other"] {
        f.model(chosen);
        let before = lock(&f.fake.state).messages.len();
        (context.run_agent)("task", None, Duration::from_secs(30), &|| false, &|_| {}).unwrap();
        f.app.inner.run_subagent_task(&f.session.id, "t").unwrap();
        assert_eq!(f.messages_after(before), [on(chosen, ""), on(chosen, "")]);
    }
    f.app.shutdown();
}

#[test]
fn the_advisor_takes_its_specs_effort() {
    let f = fixture("models:\n  advisor: v:xhigh\n  reasoning_effort: low\n");
    let before = lock(&f.fake.state).messages.len();
    f.app.inner.advisor_opinion(
        &f.session.id,
        f.workspace.path(),
        "ref",
        "a plan",
        "content",
    );
    assert_eq!(f.messages_after(before), [on("v", "xhigh")]);
    f.app.shutdown();
}

#[test]
fn a_child_without_a_suffix_sets_no_effort() {
    // The config's effort and the parent's choice are not the child's.
    for subagent in ["  subagent: s\n", ""] {
        let f = fixture(&format!(
            "models:\n  default: a\n{subagent}  advisor: v\n  reasoning_effort: high\n"
        ));
        f.effort(ReasoningEffort::Max);
        f.app.inner.run_subagent_task(&f.session.id, "t").unwrap();
        f.app.inner.advisor_opinion(
            &f.session.id,
            f.workspace.path(),
            "ref",
            "a plan",
            "content",
        );
        let config = f.app.inner.load_config(f.workspace.path()).unwrap();
        let run = crate::workflow::WorkflowRun::new(
            "run".into(),
            "t".into(),
            String::new(),
            json!({}),
            f.workspace.path().to_path_buf(),
            f.session.id.clone(),
        );
        let context =
            f.app
                .inner
                .workflow_context(&run, f.workspace.path(), &f.session.id, &config);
        (context.run_agent)("task", None, Duration::from_secs(30), &|| false, &|_| {}).unwrap();
        assert_eq!(lock(&f.fake.state).messages.len(), 3);
        assert_eq!(lock(&f.fake.state).efforts_set, Vec::<String>::new());
        f.app.shutdown();
    }
}

#[test]
fn a_profile_of_the_jcode_config_is_a_model_prefix() {
    // The jcode home of the tests; no other test uses this profile name.
    let home = crate::dirs::test_state_root().join("jcode-home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "[providers.eht-test-proxy]\n").unwrap();
    let f = fixture("models:\n  default: eht-test-proxy:qwen\n");
    assert_eq!(f.turn(), [on("eht-test-proxy:qwen", "")]);
    f.model("eht-test-proxy:other");
    assert_eq!(f.turn(), [on("eht-test-proxy:other", "")]);
    assert!(f.app.set_model(&f.session.id, "opus:hgih").is_err());
    f.app.shutdown();
}
