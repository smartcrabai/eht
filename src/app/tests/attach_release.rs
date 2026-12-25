//! jcode frees the runtime of a Session whose turn failed only a moment after
//! its connection closed; what follows must not meet that window.

use super::*;
use crate::testharness::FakeFailure;

/// (what failed, message, whether text was streamed first, whether the message
/// never reached the transcript)
const FAILURES: [(&str, &str, bool, bool); 4] = [
    (
        "quota",
        "429 Too Many Requests: usage_limit_reached",
        false,
        false,
    ),
    (
        "connection",
        "error sending request: connection reset by peer",
        false,
        true,
    ),
    ("auth", "401 Unauthorized: invalid API key", false, true),
    ("cut answer", "stream ended unexpectedly", true, false),
];

#[test]
fn after_a_failed_turn_the_session_stays_usable() {
    for (what, message, partial, unaccepted) in FAILURES {
        let fake = FakeHarness::start();
        let app = app_with_sink(&fake, Arc::new(Recorder::default()));
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().to_string_lossy();
        let session = app.seed_session(dir.path(), "sdk-session", SessionStatus::Idle);
        // A first turn, so that the Session has a transcript.
        send_and_settle(&fake, &app, &session.id);
        let model = lock(&fake.state).messages[0].0.clone();
        lock(&fake.state)
            .failures
            .entry(model)
            .or_default()
            .push_back(FakeFailure {
                message: message.to_string(),
                partial,
                tool: false,
                unaccepted,
            });
        app.send_prompt(&session.id, "hello").unwrap();
        wait_until(|| app.require_session(&session.id).unwrap().status == SessionStatus::Error);

        let refuse = || lock(&fake.state).attach_refusals = 2;
        refuse();
        app.models_for(&session.id, &[], None)
            .map(|_| ())
            .or_else(|error| {
                // The fake offers no model without a login.
                assert!(
                    error.to_string().contains("offers no model"),
                    "{what}: {error:#}"
                );
                Ok::<_, anyhow::Error>(())
            })
            .unwrap();
        std::thread::sleep(ATTACH_LINGER);
        refuse();
        app.mcp_runtime(&session.id)
            .unwrap_or_else(|error| panic!("{what}: /mcp: {error:#}"));
        refuse();
        app.resume_session(&session.id)
            .unwrap_or_else(|error| panic!("{what}: resume: {error:#}"));
        // A second eht on the same Session list.
        let second = Arc::new(EhtApp {
            inner: Arc::new(Inner::new(
                Arc::new(Recorder::default()),
                Arc::clone(&app.inner.connect),
                None,
                app.inner.state_root.clone(),
            )),
        });
        second.open_workspace(&workspace).unwrap();
        refuse();
        second
            .resume_session(&session.id)
            .unwrap_or_else(|error| panic!("{what}: second eht: {error:#}"));
    }
}

#[test]
fn a_request_that_follows_another_reuses_its_connection() {
    let fake = FakeHarness::start();
    let app = app_with_sink(&fake, Arc::new(Recorder::default()));
    let dir = tempfile::tempdir().unwrap();
    let session = app.seed_session(dir.path(), "sdk-session", SessionStatus::Idle);
    send_and_settle(&fake, &app, &session.id);
    let before = lock(&fake.state).attach_count;
    app.list_skills(&session.id).unwrap();
    app.list_skills(&session.id).unwrap();
    assert_eq!(lock(&fake.state).attach_count, before + 1);
}
