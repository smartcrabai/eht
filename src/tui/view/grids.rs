//! Fixed symbol grids for the single-session screen.

#![allow(clippy::expect_used)]

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};

use super::test_support::{rows, snapshot};
use super::{Focus, Model};
use crate::tui::files::FileIndex;
use crate::types::VisibilitySettings;

const COMPOSER_HINT: &str = "› Message eht · /help for commands";
const SESSION_FOOTER: &str = "m-1 · high · /w";

#[test]
fn startup_grids() {
    let model = Model::new("/w".into(), VisibilitySettings::default());
    for (size, blank_rows) in [(WIDE, 24), (NARROW, 18)] {
        Grid {
            size,
            transcript: &[],
            blank_rows,
            dock: &[],
            composer: COMPOSER_HINT,
            footer: ("default model · default effort · /w", "Ctrl-D quit"),
        }
        .assert(&model);
    }
}

#[test]
fn running_tool_grids() {
    let mut model = session("running");
    model.input = "Inspect the file".into();
    press(&mut model, KeyCode::Enter);
    model.deliver_pending();
    stream(
        &mut model,
        json!({"category": "userOutput", "text": "Checking the file."}),
    );
    stream(
        &mut model,
        json!({"category": "thought", "text": "hidden thought"}),
    );
    stream(
        &mut model,
        json!({"tool": {
            "callId": "read-1", "name": "read", "input": "{}", "displayArgument": "notes.txt",
            "output": "", "state": "running", "elapsedMs": 250
        }}),
    );
    model.apply_event(
        "skill.state",
        &json!({"sessionRef": "grid-ref", "phase": "active", "steps": 1}),
    );
    for (size, blank_rows) in [(WIDE, 20), (NARROW, 14)] {
        Grid {
            size,
            transcript: &[
                "› Inspect the file",
                "• Checking the file.",
                "● read notes.txt · running 0.2s",
            ],
            blank_rows,
            dock: &["⠋ Working (0s · Esc to interrupt) · SKILL.state step 2"],
            composer: COMPOSER_HINT,
            footer: (SESSION_FOOTER, "running"),
        }
        .assert(&model);
    }
}

/// Full-width characters fill two cells; the second one reads as a space.
#[test]
fn multiline_composer_grids() {
    let mut model = session("idle");
    model.on_paste("one\ntwo\n三行目");
    for (size, blank_rows) in [(WIDE, 22), (NARROW, 16)] {
        Grid {
            size,
            transcript: &[],
            blank_rows,
            dock: &[],
            composer: "› one\n  two\n  三 行 目",
            footer: (SESSION_FOOTER, "ready"),
        }
        .assert(&model);
    }
    model.on_paste("\n4\n5\n6\n7\n8");
    for (size, blank_rows) in [(WIDE, 19), (NARROW, 13)] {
        Grid {
            size,
            transcript: &[],
            blank_rows,
            dock: &[],
            composer: "› 三 行 目\n  4\n  5\n  6\n  7\n  8",
            footer: (SESSION_FOOTER, "ready"),
        }
        .assert(&model);
    }
}

#[test]
fn suggestion_grids() {
    let mut model = session("idle");
    model.files = FileIndex::listed(
        "/w",
        &["docs/notes.md", "notes.txt", "src/note.rs", "readme"],
    );
    for (draft, dock) in [
        (
            "/mo",
            vec![
                "› /mode interactive|plangoal  set the session mode",
                "  /model <id>                 set the model",
            ],
        ),
        (
            "/",
            vec![
                "› /browse                     open the latest card in terminal-browser",
                "  /copy                       copy the latest response",
                "  /effort <level>             set the reasoning effort",
                "  /help                       list commands and keys",
                "  /mode interactive|plangoal  set the session mode",
                "  /model <id>                 set the model",
            ],
        ),
        (
            "read @note",
            vec!["› @docs/notes.md", "  @notes.txt", "  @src/note.rs"],
        ),
    ] {
        model.input = draft.into();
        for (size, rows) in [(WIDE, 24), (NARROW, 18)] {
            Grid {
                size,
                transcript: &[],
                blank_rows: rows - dock.len(),
                dock: &dock,
                composer: &format!("› {draft}"),
                footer: (SESSION_FOOTER, "ready"),
            }
            .assert(&model);
        }
    }
}

#[test]
fn multiline_answer_grids() {
    let mut model = session("waitingForInput");
    question(&mut model, "why", "Why this format?", &[]);
    model.on_paste("short\nand 平易");
    for (size, blank_rows) in [(WIDE, 18), (NARROW, 12)] {
        Grid {
            size,
            transcript: &[],
            blank_rows,
            dock: &[
                "─",
                "? Question",
                "Why this format?",
                "Answer: short",
                "        and 平 易",
                "↑↓ / Shift-PgUp/Dn scroll · type answer · Enter send · Tab message",
            ],
            composer: "› Tab to message eht",
            footer: (SESSION_FOOTER, "waiting"),
        }
        .assert(&model);
    }
}

const QUESTION_HINT: &str =
    "↑↓ select · 1–9 send if answer empty · Shift-PgUp/Dn scroll · Enter · Tab";

fn question(model: &mut Model, id: &str, title: &str, options: &[&str]) {
    model.apply_event(
        "tool.question",
        &json!({"requestId": id, "sessionRef": "grid-ref", "question": title, "options": options}),
    );
}

#[test]
fn question_grids() {
    let mut model = session("waitingForInput");
    stream(
        &mut model,
        json!({"category": "userOutput", "text": "Choose an output format."}),
    );
    model.input = "Preserved draft".into();
    question(&mut model, "format", "Which format?", &["Text", "JSON"]);
    press(&mut model, KeyCode::Down);
    for (size, blank_rows) in [(WIDE, 17), (NARROW, 11)] {
        Grid {
            size,
            transcript: &["• Choose an output format."],
            blank_rows,
            dock: &[
                "─",
                "? Question",
                "Which format?",
                "  1. Text",
                "› 2. JSON",
                QUESTION_HINT,
            ],
            composer: "› Preserved draft",
            footer: (SESSION_FOOTER, "waiting"),
        }
        .assert(&model);
    }
}

#[test]
fn diff_grids() {
    let mut model = session("idle");
    stream(
        &mut model,
        json!({"tool": {
            "callId": "edit-1", "name": "edit", "input": "{}", "displayArgument": "notes.txt",
            "output": "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-old\n+new",
            "state": "done", "elapsedMs": 250
        }}),
    );
    for (size, blank_rows) in [(WIDE, 18), (NARROW, 12)] {
        Grid {
            size,
            transcript: &[
                "● edit notes.txt · done 0.2s",
                "  --- a/notes.txt",
                "  +++ b/notes.txt",
                "  @@ -1 +1 @@",
                "  -old",
                "  +new",
            ],
            blank_rows,
            dock: &[],
            composer: COMPOSER_HINT,
            footer: (SESSION_FOOTER, "Ctrl-D quit"),
        }
        .assert(&model);
    }
}

#[test]
fn workflows_grids() {
    let mut model = session("idle");
    stream(
        &mut model,
        json!({"category": "userOutput", "text": "Build started."}),
    );
    model.workflows.open = true;
    model.focus = Focus::Workflows;
    model.set_workflow_runs(vec![crate::workflow::WorkflowRunView {
        id: "grid-run".into(),
        name: "Build".into(),
        status: "running".into(),
        agents: vec![],
        phases: vec![],
        outcome: None,
    }]);
    for (size, blank_rows, heading, continuation) in [
        (
            WIDE,
            19,
            "Workflows · ↑↓ select · Enter drill · Esc hide · p pause/resume · x stop · r restart · s save · f",
            "filter",
        ),
        (
            NARROW,
            13,
            "Workflows · ↑↓ select · Enter drill · Esc hide · p pause/resume · x stop · r",
            "restart · s save · f filter",
        ),
    ] {
        Grid {
            size,
            transcript: &["• Build started."],
            blank_rows,
            dock: &[
                "─",
                heading,
                continuation,
                "> Build · running · 0 agents · idle",
            ],
            composer: "› Tab to message eht",
            footer: (SESSION_FOOTER, "running · 0/0 agents · Build"),
        }
        .assert(&model);
    }
}

#[test]
fn error_grids() {
    let mut model = session("error");
    stream(
        &mut model,
        json!({"error": true, "text": "Provider rejected request"}),
    );
    for (size, blank_rows) in [(WIDE, 23), (NARROW, 17)] {
        Grid {
            size,
            transcript: &["✗ Provider rejected request"],
            blank_rows,
            dock: &[],
            composer: COMPOSER_HINT,
            footer: (SESSION_FOOTER, "error"),
        }
        .assert(&model);
    }
}

#[test]
fn extra_transcript_row_changes_the_grid() {
    let mut session_model = session("idle");
    let baseline = rows(&snapshot(&session_model, WIDE.0, WIDE.1));
    stream(
        &mut session_model,
        json!({"category": "userOutput", "text": "Unexpected row"}),
    );
    assert_ne!(rows(&snapshot(&session_model, WIDE.0, WIDE.1)), baseline);
}

const WIDE: (u16, u16) = (100, 30);
const NARROW: (u16, u16) = (76, 24);

#[test]
fn oversized_workflows_grids_keep_the_selection_visible() {
    use ratatui::style::{Color, Modifier};

    use crate::{
        tui::model::{Action, QuestionView},
        workflow::{WorkflowAgentView, WorkflowRunView},
    };

    for (width, height) in [WIDE, NARROW] {
        let mut model = session("idle");
        stream(
            &mut model,
            json!({"category": "userOutput", "text": "Transcript stays"}),
        );
        model.input = "draft stays".into();
        let phase = format!("Phase {}", "界".repeat(500));
        let agent = |seq, label| WorkflowAgentView {
            seq,
            phase: Some(phase.clone()),
            label,
            prompt: String::new(),
            status: "running".into(),
            attempts: 1,
            result: None,
            error: None,
            tool_calls: vec![],
        };
        model.set_workflow_runs(vec![WorkflowRunView {
            id: "oversized-run".into(),
            name: format!("Build {}", "界".repeat(500)),
            status: "running".into(),
            agents: vec![
                agent(0, Some(format!("Named {}", "界".repeat(500)))),
                agent(1, None),
            ],
            phases: vec![phase.clone()],
            outcome: None,
        }]);
        model.workflows.open = true;
        model.focus = Focus::Workflows;
        if (width, height) == NARROW {
            model.questions.push(QuestionView {
                request_id: "question".into(),
                session_ref: "grid-ref".into(),
                question: "Keep this question visible?".into(),
                options: None,
                browser_url: None,
                permission: false,
            });
        }
        let buffer = snapshot(&model, width, height);
        let screen = rows(&buffer);
        assert!(
            screen.iter().any(|row| row.starts_with("> Build ")
                && row
                    .trim_end()
                    .ends_with(" · running · 2 agents · 2 running")),
            "{screen:?}"
        );
        for text in ["Transcript stays", "› draft stays"] {
            assert!(screen.iter().any(|row| row.contains(text)), "{screen:?}");
        }
        if (width, height) == NARROW {
            assert!(
                screen
                    .iter()
                    .any(|row| row.contains("Keep this question visible?"))
            );
        }
        for (key, action) in [
            ('p', Action::WorkflowPause("oversized-run".into())),
            ('x', Action::WorkflowStopRun("oversized-run".into())),
        ] {
            assert_eq!(
                model.on_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)),
                Some(action)
            );
        }
        press(&mut model, KeyCode::Enter);
        let screen = rows(&snapshot(&model, width, height));
        assert!(
            screen
                .iter()
                .any(|row| row.starts_with("> Phase ") && row.trim_end().ends_with(" — 2 running")),
            "{screen:?}"
        );
        press(&mut model, KeyCode::Enter);
        for prefix in ["> #0  Named ", "> #1  agent 1 · running"] {
            let buffer = snapshot(&model, width, height);
            let screen = rows(&buffer);
            let y = (0..height)
                .find(|&y| {
                    let row = &screen[usize::from(y)];
                    row.starts_with(prefix) && row.trim_end().ends_with(" · running")
                })
                .unwrap_or_else(|| panic!("{screen:?}"));
            assert_eq!(buffer[(2, y)].fg, Color::DarkGray);
            assert_eq!(buffer[(6, y)].fg, Color::Green);
            assert!(buffer[(6, y)].modifier.contains(Modifier::REVERSED));
            press(&mut model, KeyCode::Down);
        }
    }
}

fn session(status: &str) -> Model {
    let mut model = Model::new("/w".into(), VisibilitySettings::default());
    model.apply_event(
        "sessions",
        &json!({"sessions": [{
            "id": "grid-session", "provider": "auto", "status": status, "nativeRef": "grid-ref",
            "createdAt": "2026-12-19T00:00:00.000Z", "workspace": {"path": "/w"},
            "model": "m-1", "fastMode": false, "reasoningEffort": "high",
            "capabilities": {
                "supportsNativePlanMode": false, "supportsMidSessionModelSwitch": true,
                "supportsPerToolDisable": true, "supportsCustomToolApi": true,
                "supportsPermissionCallback": false, "nativeSessionStoreVerified": true
            }
        }]}),
    );
    model
}

fn stream(model: &mut Model, mut payload: Value) {
    payload["sessionRef"] = json!("grid-ref");
    model.apply_event("stream", &payload);
}

fn press(model: &mut Model, code: KeyCode) {
    let _ = model.on_key(KeyEvent::new(code, KeyModifiers::NONE));
}

struct Grid<'a> {
    size: (u16, u16),
    transcript: &'a [&'a str],
    blank_rows: usize,
    dock: &'a [&'a str],
    composer: &'a str,
    footer: (&'a str, &'a str),
}

impl Grid<'_> {
    fn assert(self, model: &Model) {
        let (width, height) = self.size;
        let columns = usize::from(width);
        let mut expected = vec![
            format!("eht {} · /w", env!("CARGO_PKG_VERSION")),
            "/help commands · eht --continue resumes".into(),
        ];
        expected.extend(self.transcript.iter().map(|row| (*row).to_owned()));
        expected.extend(std::iter::repeat_n(String::new(), self.blank_rows));
        expected.extend(self.dock.iter().map(|row| {
            if *row == "─" {
                "─".repeat(columns)
            } else {
                (*row).to_owned()
            }
        }));
        expected.push("─".repeat(columns));
        expected.extend(self.composer.lines().map(str::to_owned));
        expected.extend([
            "─".repeat(columns),
            format!(
                "{}{}{}",
                self.footer.0,
                " ".repeat(columns - self.footer.0.chars().count() - self.footer.1.chars().count()),
                self.footer.1,
            ),
        ]);
        assert_eq!(expected.len(), usize::from(height), "expected grid height");
        let actual = rows(&snapshot(model, width, height));
        assert_eq!(actual.len(), expected.len(), "{width}×{height} grid height");
        for (y, (actual, mut expected)) in actual.into_iter().zip(expected).enumerate() {
            expected.push_str(&" ".repeat(columns - expected.chars().count()));
            let actual = if expected.starts_with("⠋ Working (0s") {
                normalize_working_clock(&actual)
            } else {
                actual
            };
            assert_eq!(actual, expected, "{width}×{height}, row {}", y + 1);
        }
    }
}

// The wall clock is not injectable here. Only canonicalize a valid spinner
// and decimal elapsed time; the row position, labels, and padding stay pinned.
fn normalize_working_clock(row: &str) -> String {
    let spinner = row
        .chars()
        .next()
        .unwrap_or_else(|| panic!("empty working row"));
    assert!("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(spinner), "{row}");
    let (seconds, suffix) = row[spinner.len_utf8()..]
        .strip_prefix(" Working (")
        .and_then(|rest| rest.split_once('s'))
        .unwrap_or_else(|| panic!("missing elapsed time: {row}"));
    assert!(
        !seconds.is_empty() && seconds.bytes().all(|byte| byte.is_ascii_digit()),
        "{row}"
    );
    format!("⠋ Working (0s{suffix}{}", " ".repeat(seconds.len() - 1))
}
