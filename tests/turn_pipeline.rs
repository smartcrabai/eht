//! End-to-end proof of one turn through the public API: `EhtApp::new` ->
//! `open_workspace` -> `create_session` -> `send_prompt` -> UI events, with a
//! stub standing in for the jcode CLI.
//!
//! This is the only seam the unit tests cannot reach, because it spans the
//! orchestrator, the subprocess driver and the NDJSON fold at once. The stub
//! also records its argv, which is how the `--resume` wiring (jcode's session
//! id captured from turn 1 and fed back on turn 2) is pinned.
#![allow(clippy::unwrap_used, reason = "test")]
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eht::app::{EhtApp, EventSink};
use eht::types::ReasoningEffort;
use serde_json::Value;

/// Stub jcode: answers the two probes `EhtApp::new`/`list_providers` make, and
/// streams a fixed NDJSON turn for `run`. Every invocation appends its argv to
/// `$STUB_ARGV_LOG` so the test can assert what EHT actually spawned.
const STUB: &str = r#"#!/bin/sh
printf 'ARGV=%s JCODE_HOME=%s SERVICE_TIER=%s OPENAI_EFFORT=%s ANTHROPIC_EFFORT=%s\n' "$*" "$JCODE_HOME" "$JCODE_OPENAI_SERVICE_TIER" "$JCODE_OPENAI_REASONING_EFFORT" "$JCODE_ANTHROPIC_REASONING_EFFORT" >> "$STUB_ARGV_LOG"
case "$*" in
  *"version --json"*)
    echo '{"semver":"0.84.0"}'
    ;;
  *"auth status --json"*)
    echo '{"any_available":true,"providers":[{"id":"stub","display_name":"Stub","status":"available","method":"API key"}]}'
    ;;
  *"done-only"*)
    echo '{"type":"start","session_id":"sess-1","model":"stub-model","provider":"Stub"}'
    echo '{"type":"done","text":"only from done","session_id":"sess-1"}'
    ;;
  *"run --ndjson"*)
    echo '{"type":"start","session_id":"sess-1","model":"stub-model","provider":"Stub"}'
    echo '{"type":"connection_phase","phase":"sending request"}'
    echo '{"type":"reasoning_delta","text":"thinking"}'
    echo '{"type":"text_delta","text":"hello "}'
    echo '{"type":"text_delta","text":"world"}'
    echo 'not json at all'
    echo '{"type":"message_end","stop_reason":"end_turn"}'
    echo '{"type":"done","text":"hello world","session_id":"sess-1"}'
    ;;
  *)
    echo "unexpected stub invocation: $*" >&2
    exit 64
    ;;
esac
"#;

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<(String, Value)>>,
}

impl EventSink for Recorder {
    fn emit(&self, event: &str, payload: Value) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((event.to_string(), payload));
    }
}

impl Recorder {
    fn snapshot(&self) -> Vec<(String, Value)> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Waits for the turn to settle: at least one `stream` event, then a
    /// `sessions` event emitted after it carrying `status`. Waiting only on
    /// `sessions`+idle would match the freshly created Session and race the
    /// turn.
    fn await_settled_turn(&self, status: &str, after: usize) -> Vec<(String, Value)> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let events = self.snapshot();
            let recent = &events[after..];
            let last_stream = recent.iter().rposition(|(name, _)| name == "stream");
            if let Some(at) = last_stream {
                let settled = recent[at..].iter().any(|(name, payload)| {
                    name == "sessions"
                        && payload["sessions"]
                            .as_array()
                            .is_some_and(|s| s.iter().any(|v| v["status"] == status))
                });
                if settled {
                    return events;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("turn never settled to {status}: {:#?}", self.snapshot());
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "this acceptance test exercises the complete multi-turn pipeline"
)]
fn a_turn_streams_to_the_ui_and_resumes_the_jcode_session() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let stub = root.path().join("jcode-stub.sh");
    std::fs::write(&stub, STUB).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let argv_log = root.path().join("argv.log");

    // The ambient jcode home every child must inherit: EHT never overrides it.
    let ambient_home = root.path().join("ambient-home");

    // SAFETY: a single #[test] owns this process; nothing else reads the env.
    unsafe {
        std::env::set_var("EHT_JCODE_BINARY", &stub);
        std::env::set_var("STUB_ARGV_LOG", &argv_log);
        std::env::set_var("JCODE_HOME", &ambient_home);
        std::env::set_var("JCODE_OPENAI_SERVICE_TIER", "priority");
    }

    let recorder = Arc::new(Recorder::default());
    let app = EhtApp::new(Arc::clone(&recorder) as Arc<dyn EventSink>).unwrap();
    assert!(
        ambient_home.join("mcp.json").is_file(),
        "the MCP bridge registration lands in the ambient jcode home"
    );

    app.open_workspace(workspace.to_str().unwrap()).unwrap();

    let session = app
        .create_session("stub", workspace.to_str().unwrap())
        .unwrap();
    app.set_run_options(&session.id, true, Some(ReasoningEffort::High))
        .unwrap();

    app.send_prompt(&session.id, "hi").unwrap();
    let events = recorder.await_settled_turn("idle", 0);

    // The turn's visible output reached the UI, split by category.
    let streams: Vec<(&str, &str)> = events
        .iter()
        .filter(|(name, _)| name == "stream")
        .map(|(_, p)| {
            (
                p["category"].as_str().unwrap_or_default(),
                p["text"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert!(
        streams.contains(&("userOutput", "hello ")) && streams.contains(&("userOutput", "world")),
        "user-facing deltas must stream as userOutput: {streams:?}"
    );
    assert!(
        !streams.iter().any(|(_, text)| *text == "hello world"),
        "done text must not duplicate streamed user output: {streams:?}"
    );
    assert!(
        streams.contains(&("thought", "thinking")),
        "reasoning must stream as thought: {streams:?}"
    );

    // Turn 2 must resume that jcode session instead of starting a new one.
    app.set_run_options(&session.id, false, Some(ReasoningEffort::Xhigh))
        .unwrap();
    let before_second_turn = recorder.snapshot().len();
    app.send_prompt(&session.id, "again").unwrap();
    let _ = recorder.await_settled_turn("idle", before_second_turn);
    let argv = std::fs::read_to_string(&argv_log).unwrap();
    let runs: Vec<&str> = argv
        .lines()
        .filter(|line| line.contains("run --ndjson"))
        .collect();
    assert_eq!(runs.len(), 2, "two turns were sent: {argv}");
    assert!(
        !runs[0].contains("--resume"),
        "the first turn has no session to resume: {}",
        runs[0]
    );
    assert!(
        runs[1].contains("--resume sess-1"),
        "the second turn resumes jcode's session: {}",
        runs[1]
    );
    let expected_home = format!("JCODE_HOME={}", ambient_home.display());
    assert!(
        argv.lines().all(|line| line.contains(&expected_home)),
        "version, auth and run probes must inherit the ambient jcode home: {argv}"
    );
    assert!(
        runs[0].contains("SERVICE_TIER=priority")
            && runs[0].contains("OPENAI_EFFORT=high")
            && runs[0].contains("ANTHROPIC_EFFORT=high"),
        "Fast/high settings must reach the first child only: {}",
        runs[0]
    );
    assert!(
        runs[1].contains("SERVICE_TIER=off")
            && runs[1].contains("OPENAI_EFFORT=xhigh")
            && runs[1].contains("ANTHROPIC_EFFORT=xhigh"),
        "Fast off must override inherited priority and update effort: {}",
        runs[1]
    );

    let before_done_only = recorder.snapshot().len();
    app.send_prompt(&session.id, "done-only").unwrap();
    let done_only_events = recorder.await_settled_turn("idle", before_done_only);
    let done_only_streams: Vec<(&str, &str)> = done_only_events
        .iter()
        .skip(before_done_only)
        .filter(|(name, _)| name == "stream")
        .map(|(_, p)| {
            (
                p["category"].as_str().unwrap_or_default(),
                p["text"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        done_only_streams,
        vec![("userOutput", "only from done")],
        "done.text is the one visible response when no delta streamed"
    );

    let argv = std::fs::read_to_string(&argv_log).unwrap();
    let runs: Vec<&str> = argv
        .lines()
        .filter(|line| line.contains("run --ndjson"))
        .collect();
    assert_eq!(runs.len(), 3, "three turns were sent: {argv}");
    assert!(
        runs[2].contains("--resume sess-1"),
        "the done-only turn resumes jcode's session: {}",
        runs[2]
    );

    app.shutdown();
    let reloaded = EhtApp::new(Arc::clone(&recorder) as Arc<dyn EventSink>).unwrap();
    reloaded
        .open_workspace(workspace.to_str().unwrap())
        .unwrap();
    let restored = reloaded.list_sessions();
    assert!(!restored[0].fast_mode);
    assert_eq!(restored[0].reasoning_effort, Some(ReasoningEffort::Xhigh));
    let explicit_none = reloaded
        .set_run_options(&restored[0].id, false, Some(ReasoningEffort::None))
        .unwrap();
    assert_eq!(
        serde_json::to_value(&explicit_none).unwrap()["reasoningEffort"],
        "none"
    );
    reloaded.shutdown();
}
