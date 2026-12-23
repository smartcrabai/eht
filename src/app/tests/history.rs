//! Resuming a Session shows its stored conversation like the live one.

use jcode_sdk::api::{HistoryMessage, HistoryTool};

use super::*;
use crate::tui::model::{Action, Model};

fn row(role: &str, content: &str) -> HistoryMessage {
    HistoryMessage {
        response_stats: None,
        role: role.into(),
        content: content.into(),
        tool: None,
    }
}

fn tool_row(name: &str, input: Value, output: &str) -> HistoryMessage {
    HistoryMessage {
        tool: Some(HistoryTool {
            id: "call-1".into(),
            name: name.into(),
            input,
        }),
        ..row("tool", output)
    }
}

/// `eht --resume <id>` on a daemon that stores `history`.
fn resumed(history: Vec<HistoryMessage>, refuse: bool) -> (Model, String) {
    let fake = FakeHarness::start();
    {
        let mut state = lock(&fake.state);
        state.history = history;
        state.refuse_history = refuse;
    }
    let sink = Arc::new(Recorder::default());
    let app =
        EhtApp::new_for_tests_with_client(Arc::clone(&sink) as Arc<dyn EventSink>, fake.client());
    let workspace = tempfile::tempdir().unwrap();
    let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
    let mut model = Model::new("/w".into(), VisibilitySettings::default());
    // Resuming twice must not show the conversation twice.
    for _ in 0..2 {
        let action = Action::ResumeSession(session.id.clone());
        let select = crate::tui::execute(&app, action).unwrap().unwrap();
        for (event, payload) in lock(&sink.events).drain(..).chain([select]) {
            model.apply_event(&event, &payload);
        }
    }
    let rows = screen_rows(&render_turn(&model, 100, 40)).join("\n");
    (model, rows)
}

#[test]
fn resuming_restores_the_transcript() {
    let (_, rows) = resumed(
        vec![
            row("user", "check the notes"),
            row("assistant", "Reading them."),
            tool_row("read", json!({"file_path": "notes.txt"}), "first note"),
            row("assistant", "All good."),
        ],
        false,
    );
    let mut from = 0;
    for expected in [
        "› check the notes",
        "• Reading them.",
        "● read notes.txt  1 line · done",
        "• All good.",
    ] {
        let at = rows[from..].find(expected);
        from += at.unwrap_or_else(|| panic!("missing or misplaced {expected}:\n{rows}"));
    }
    assert_eq!(rows.matches("check the notes").count(), 1, "{rows}");
    assert!(!rows.contains("first note"), "{rows}");
}

#[test]
fn restored_rows_look_like_live_ones() {
    let plan = json!({
        "title": "Tidy the notes", "html": "<p>Sort them</p>",
        "options": ["one", "two", "three", "four", "five"]
    });
    let html = json!({"blocks": [{
        "row": 0, "col": 0, "rowSpan": 1, "colSpan": 1, "contentType": "text", "content": "a card"
    }]});
    let mut prompt = expand_ultracode("ultracode sort the notes");
    prompt = format!("{PLANGOAL_PREAMBLE} Details.{USER_INPUT_MARKER}{prompt}");
    let state = json!({"goal": "hidden goal"});
    let spec = crate::skill_state::coding_spec();
    let step = crate::skill_state::step_prompt(&spec, &state, "hidden observation");
    let (model, rows) = resumed(
        vec![
            row("user", &prompt),
            row("user", &step),
            row("user", crate::skill_state::STEP_NUDGE),
            row("user", "<system-reminder>hidden reminder</system-reminder>"),
            row("system", "hidden notice"),
            row(
                "assistant",
                "*\u{2063}think \\*twice\\*\u{2063}*  \n\nThe *answer*",
            ),
            tool_row("bash", json!({"command": "true"}), ""),
            // Providers may use a call id again in a later turn.
            tool_row("bash", json!({"command": "false"}), "Error: exit code 1"),
            tool_row("eht_html", html, "{}"),
            tool_row("eht_plan", plan, "{}"),
            row("error", "the provider was busy"),
        ],
        false,
    );
    for expected in [
        "› ultracode sort the notes",
        "• The *answer*",
        "● bash true · done ",
        "● bash false · failed ",
        "exit code 1",
        "a card",
        "Plan: Tidy the notes",
        "✗ the provider was busy",
    ] {
        assert!(rows.contains(expected), "missing {expected}:\n{rows}");
    }
    let transcript = model.transcript("sdk-session");
    assert!(transcript.iter().any(|entry| entry.text == "think *twice*"));
    assert!(!format!("{transcript:?}").contains("hidden"), "{rows}");
}

#[test]
fn a_restored_transcript_keeps_the_size_limit() {
    let mut history: Vec<_> = (0..2_000)
        .map(|n| row("user", &format!("{n} {}", "x".repeat(1_000))))
        .collect();
    history.push(row("assistant", "the end"));
    let (model, rows) = resumed(history, false);
    let transcript = model.transcript("sdk-session");
    let size: usize = transcript.iter().map(|entry| entry.text.len()).sum();
    let limit = crate::tui::model::MAX_TRANSCRIPT_BYTES;
    assert!(size <= limit && size > limit - 2_000, "{size}");
    assert!(rows.contains("the end"));

    let (model, _) = resumed(vec![row("assistant", &"y".repeat(limit + 1))], false);
    assert_eq!(model.transcript("sdk-session").len(), 1);
}

#[test]
fn a_session_without_its_history_still_resumes() {
    let (model, rows) = resumed(vec![row("user", "lost")], true);
    assert!(
        rows.contains("✗ could not restore the transcript"),
        "{rows}"
    );
    assert!(model.current().is_some());
}

#[test]
fn inputs_wait_for_the_transcript() {
    let fake = FakeHarness::start();
    let sink = Arc::new(Recorder::default());
    let app =
        EhtApp::new_for_tests_with_client(Arc::clone(&sink) as Arc<dyn EventSink>, fake.client());
    let workspace = tempfile::tempdir().unwrap();
    let session = app.seed_session(workspace.path(), "sdk-session", SessionStatus::Idle);
    let run_options = |fast| app.inner.sessions.set_run_options(&session.id, fast, None);
    run_options(true).unwrap();
    app.resume_session(&session.id).unwrap();
    run_options(false).unwrap();
    sink.clear();
    lock(&app.inner.restoring).insert(session.id.clone());
    app.accept_input(&session.id, "id".into(), "early".into());
    app.deliver_inputs(&session.id).unwrap();
    assert_eq!(lock(&fake.state).delivered, [""; 0]);
    app.resume_session(&session.id).unwrap();
    wait_until(|| !sink.payloads("input.delivered").is_empty());
    let events = lock(&sink.events);
    let place = |name: &str| events.iter().position(|(event, _)| event == name).unwrap();
    assert!(place("history") < place("input.delivered"));
}
