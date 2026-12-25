//! Fixed symbol grids for the single-session screen.

#![allow(clippy::expect_used)]

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;
use serde_json::{Value, json};

use super::test_support::{rows, snapshot};
use super::{Focus, Model};
use crate::event::{ToolBlock, ToolState};
use crate::tui::files::FileIndex;
use crate::types::{VisibilityMode, VisibilitySettings};

const COMPOSER_HINT: &str = "› Message eht  ( / commands · @ files )";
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
            footer: ("default model · default effort · /w", "? help"),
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
    for (size, blank_rows) in [(WIDE, 18), (NARROW, 12)] {
        Grid {
            size,
            transcript: &[
                "› Inspect the file",
                "",
                "• Checking the file.",
                "",
                "● read notes.txt · running 0.2s",
            ],
            blank_rows,
            dock: &["⠋ Working (0s · Esc to interrupt) · SKILL.state step 2"],
            composer: COMPOSER_HINT,
            footer: (SESSION_FOOTER, "running · Ctrl-E expand · ? help"),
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
    const COMMAND_HINT: &str = "↑↓ select · Tab complete · Enter run · Esc close";
    let mut model = session("idle");
    model.files = FileIndex::listed(
        "/w",
        &["docs/notes.md", "notes.txt", "src/note.rs", "readme"],
    );
    for (draft, hint, mut dock) in [
        (
            "/mo",
            COMMAND_HINT,
            vec![
                "› /mode [interactive|plangoal]   set the session mode",
                "  /model [id]                    set the model",
                "  /monitor [stop <id>|stop all]  list and stop monitors",
            ],
        ),
        (
            "/",
            COMMAND_HINT,
            vec![
                "› /auth              show the login status",
                "  /browse            open the latest card in terminal-browser",
                "  /copy              copy the latest response",
                "  /effort [level]    set the reasoning effort",
                "  /help              list commands and keys",
                "  /login [provider]  sign in to a provider",
            ],
        ),
        (
            "read @note",
            "↑↓ select · Tab insert · Esc close",
            vec!["› @docs/notes.md", "  @notes.txt", "  @src/note.rs"],
        ),
    ] {
        dock.push(hint);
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
    for (size, blank_rows) in [(WIDE, 19), (NARROW, 13)] {
        Grid {
            size,
            transcript: &[],
            blank_rows,
            dock: &[
                "─",
                "? Why this format?",
                "Answer: short",
                "        and 平 易",
                "type a free answer · Enter send · Tab to message box",
            ],
            composer: "› Tab to message eht",
            footer: (SESSION_FOOTER, "waiting · Ctrl-E expand"),
        }
        .assert(&model);
    }
}

const QUESTION_HINT: &str =
    "↑↓ or 1–2 choose · type a free answer · Enter send · Tab to message box";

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
    for (size, blank_rows) in [(WIDE, 18), (NARROW, 12)] {
        Grid {
            size,
            transcript: &["• Choose an output format."],
            blank_rows,
            dock: &[
                "─",
                "? Which format?",
                "  1. Text",
                "› 2. JSON",
                QUESTION_HINT,
            ],
            composer: "› Preserved draft",
            footer: (SESSION_FOOTER, "waiting · Ctrl-E expand"),
        }
        .assert(&model);
    }
}

/// A tool block as the event projection builds it.
fn tool(name: &str, argument: &str, output: &str, state: ToolState) -> ToolBlock {
    let mut tool = ToolBlock::new(format!("{name}-{argument}"), name.into());
    tool.set_custom_input(&json!({"path": argument}));
    tool.append_output(output);
    if state != ToolState::Running {
        tool.finish((state == ToolState::Failed).then_some(output));
    }
    tool.elapsed_ms = Some(250);
    tool
}

const EDIT_OUTPUT: &str = "Edited notes.txt: replaced 1 occurrence(s)\n9- old\n9+ new\n\n\
    File diff:\n```diff\n--- a/notes.txt\n+++ b/notes.txt\n\
    @@ -8,3 +8,4 @@\n keep\n-old\n+new\n+more\n end\n```\n";

/// One turn after another: blank lines separate turns, and tools from text.
#[test]
fn tool_grids() {
    let mut model = session("idle");
    for text in ["first", "second"] {
        model.input = text.into();
        press(&mut model, KeyCode::Enter);
        model.deliver_pending();
        if text == "first" {
            stream(
                &mut model,
                json!({"category": "userOutput", "text": "Looking."}),
            );
            let listing = "    1\tone\n    2\ttwo\n    3\tthree\n";
            for block in [
                tool("read", "notes.txt", listing, ToolState::Done),
                tool("edit", "notes.txt", EDIT_OUTPUT, ToolState::Done),
            ] {
                stream(&mut model, json!({"tool": block}));
            }
            stream(
                &mut model,
                json!({"category": "userOutput", "text": "Edited."}),
            );
        } else {
            let output = "row 1\nrow 2\nrow 3\nrow 4\nrow 5\nrow 6\nrow";
            let block = tool("bash", "count", output, ToolState::Running);
            stream(&mut model, json!({"tool": block}));
        }
    }
    let transcript = [
        "› first",
        "",
        "• Looking.",
        "",
        "● read notes.txt  3 lines · done 0.2s",
        "● edit notes.txt  +2 -1 · done 0.2s",
        "     8  keep",
        "     9 -old",
        "     9 +new",
        "    10 +more",
        "    11  end",
        "",
        "• Edited.",
        "",
        "› second",
        "",
        "● bash count · running 0.2s",
        "  └ row 3",
        "    row 4",
        "    row 5",
        "    row 6",
        "    row",
    ];
    let footer = (SESSION_FOOTER, "? help");
    Grid {
        size: WIDE,
        transcript: &transcript,
        blank_rows: 2,
        dock: &[],
        composer: COMPOSER_HINT,
        footer,
    }
    .assert(&model);
    Grid {
        size: NARROW,
        transcript: &transcript[4..],
        blank_rows: 0,
        dock: &[],
        composer: COMPOSER_HINT,
        footer,
    }
    .assert(&model);
}

#[test]
fn diff_lines_have_the_colors_of_their_change() {
    let mut model = session("idle");
    let block = tool("edit", "notes.txt", EDIT_OUTPUT, ToolState::Done);
    stream(&mut model, json!({"tool": block}));
    let buffer = snapshot(&model, NARROW.0, NARROW.1);
    let colors: Vec<_> = (3..=7).map(|y| buffer[(8, y)].fg).collect();
    let (red, green) = (Color::Red, Color::Green);
    assert_eq!(colors, [Color::Reset, red, green, green, Color::Reset]);
    assert_eq!((buffer[(18, 2)].fg, buffer[(21, 2)].fg), (green, red));
}

/// Ctrl-E, `/show tool full` and a failure show the output as it is.
#[test]
fn raw_tool_output_grids() {
    let raw = |model: &Model, header: &str, output: &str| {
        let body: Vec<_> = output.lines().map(|line| format!("  {line}")).collect();
        let mut transcript = vec![header];
        transcript.extend(body.iter().map(|line| line.trim_end()));
        for (size, rows) in [(WIDE, 24), (NARROW, 18)] {
            Grid {
                size,
                transcript: &transcript,
                blank_rows: rows - transcript.len(),
                dock: &[],
                composer: COMPOSER_HINT,
                footer: (SESSION_FOOTER, "? help"),
            }
            .assert(model);
        }
    };
    let listing = "1\tone";
    for full in [false, true] {
        for (block, header) in [
            (
                tool("edit", "a", EDIT_OUTPUT, ToolState::Done),
                "● edit a  +2 -1 · done 0.2s",
            ),
            (
                tool("bash", "a", "one\ntwo", ToolState::Running),
                "● bash a · running 0.2s",
            ),
        ] {
            let mut model = session("idle");
            let output = block.output.clone();
            stream(&mut model, json!({"tool": block}));
            if full {
                model.visibility.tool_call = VisibilityMode::Full;
            } else {
                model.expanded = true;
            }
            raw(&model, header, &output);
        }
    }
    for (block, header, output) in [
        (
            tool("read", "a", "Not found", ToolState::Failed),
            "● read a · failed 0.2s",
            "Not found",
        ),
        (
            tool("bash", "a", listing, ToolState::Done),
            "● bash a · done 0.2s",
            listing,
        ),
        (
            tool("bash", "a", EDIT_OUTPUT, ToolState::Done),
            "● bash a · done 0.2s",
            EDIT_OUTPUT,
        ),
    ] {
        let mut model = session("idle");
        stream(&mut model, json!({"tool": block}));
        if output == listing {
            // A tab has no cell of its own in the buffer.
            assert!(rows(&snapshot(&model, 76, 24))[3].starts_with("  1"));
            continue;
        }
        raw(&model, header, output);
    }
}

/// A read shows its text only while expanded, whatever it returned.
#[test]
fn read_grids() {
    use ToolState::{Done, Running};

    for (output, state, header) in [
        (
            "    1\tone\n    2\ttwo\n    3\tthree\n",
            Done,
            "  3 lines · done",
        ),
        (
            "    7\tone\n\n... 9 more lines (use offset=7 to continue)\n",
            Done,
            "  1 line · done",
        ),
        ("one\ntwo\nthree", Done, "  3 lines · done"),
        ("(empty file)", Done, "  0 lines · done"),
        ("    1\tone\n", Running, " · running"),
    ] {
        let mut model = session("idle");
        stream(
            &mut model,
            json!({"tool": tool("read", "a.txt", output, state)}),
        );
        let header = format!("● read a.txt{header} 0.2s");
        for (size, blank_rows) in [(WIDE, 23), (NARROW, 17)] {
            Grid {
                size,
                transcript: &[&header],
                blank_rows,
                dock: &[],
                composer: COMPOSER_HINT,
                footer: (SESSION_FOOTER, "? help"),
            }
            .assert(&model);
        }
        let _ = model.on_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        for (width, height) in [WIDE, NARROW] {
            let screen = rows(&snapshot(&model, width, height));
            assert_eq!(screen[2].trim_end(), header);
            let first = output
                .lines()
                .next()
                .and_then(|line| line.split('\t').next_back());
            assert!(screen[3].contains(first.expect("a line")), "{screen:?}");
        }
    }
}

/// The status stays when the hints next to it do not fit.
#[test]
fn footer_hint_grids() {
    let footer = |model: &Model, width| rows(&snapshot(model, width, 24)).swap_remove(23);
    for (status, word, hints) in [
        ("idle", "", "? help"),
        ("running", "running", " · Ctrl-E expand · ? help"),
        ("waitingForInput", "waiting", " · Ctrl-E expand · ? help"),
        ("error", "error", " · ? help"),
    ] {
        let mut model = session(status);
        let full = format!("{word}{hints}");
        // Two cells stay between the left side and the hints.
        let fits = 76 - "m-1 · high · ".chars().count() - full.chars().count() - 2;
        for (length, right) in [(fits, &*full), (fits + 1, word)] {
            model.workspace = format!("/{}", "w".repeat(length - 1));
            let right = if word.is_empty() { &full } else { right };
            let row = footer(&model, 76);
            assert!(row.ends_with(&format!(" {right}")), "{row}");
            if length == fits || !word.is_empty() {
                assert!(
                    row.starts_with(&format!("m-1 · high · {} ", model.workspace)),
                    "{row}"
                );
            }
            let row = footer(&model, 100);
            assert!(row.ends_with(&format!(" {full}")), "{row}");
        }
        // `?` is text here, so the footer does not offer it.
        model.workspace = "/w".into();
        model.input = "draft".into();
        let right = match status {
            "idle" => "ready".to_string(),
            _ => full.replace(" · ? help", ""),
        };
        assert!(footer(&model, 76).ends_with(&format!(" {right}")));
    }
}

#[test]
fn long_diffs_fold() {
    let mut model = session("idle");
    model.visibility.rolling_max_lines = 2;
    let block = tool("edit", "notes.txt", EDIT_OUTPUT, ToolState::Done);
    stream(&mut model, json!({"tool": block}));
    let screen = rows(&snapshot(&model, NARROW.0, NARROW.1));
    assert_eq!(screen[4].trim_end(), "     9 -old");
    assert_eq!(screen[5].trim_end(), "  … 3 more lines (Ctrl-E)");
}

#[test]
fn heading_names_the_session_and_shortens_the_home_directory() {
    let mut model = session("idle");
    let heading = |model: &Model| {
        let screen = rows(&snapshot(model, NARROW.0, NARROW.1));
        let heading = screen[0].trim_end().to_string();
        let version = concat!("eht ", env!("CARGO_PKG_VERSION"), " · ");
        let footer = screen[23].clone();
        (heading.strip_prefix(version).map(str::to_string), footer)
    };
    model.home = vec!["/other".into(), "/home/me".into()];
    for (workspace, label) in [
        ("/home/me/demo", "~/demo"),
        ("/home/me", "~"),
        ("/home/melon", "/home/melon"),
    ] {
        model.workspace = workspace.into();
        for (id, kind) in [("grid-session", "resumed"), ("another", "new")] {
            model.resumed = Some(id.into());
            let (title, footer) = heading(&model);
            assert_eq!(title, Some(format!("{kind} session in {label}")));
            assert!(
                footer.starts_with(&format!("m-1 · high · {label} ")),
                "{footer}"
            );
        }
    }
}

#[test]
fn workflows_grids() {
    const FOCUS_HINT: &str = "Tab moves focus between this panel and the message box";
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
    for (size, blank_rows, hints) in [
        (
            WIDE,
            18,
            &[
                "↑↓ select · Enter drill · Esc hide · p pause/resume · x stop · r restart · s save · f filter",
                FOCUS_HINT,
            ] as &[&str],
        ),
        (
            NARROW,
            11,
            &[
                "↑↓ select · Enter drill · Esc hide · p pause/resume · x stop · r restart",
                "s save · f filter",
                FOCUS_HINT,
            ],
        ),
    ] {
        Grid {
            size,
            transcript: &["• Build started."],
            blank_rows,
            dock: &[
                &["─", "Workflows", "> Build · running · 0 agents · idle"],
                hints,
            ]
            .concat(),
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
            footer: (SESSION_FOOTER, "error · ? help"),
        }
        .assert(&model);
    }
}

/// One row for each queued input, and at most three.
#[test]
fn queued_input_grids() {
    let mut model = session("idle");
    let send = |model: &mut Model, text: &str| {
        model.on_paste(text);
        press(model, KeyCode::Enter);
    };
    send(&mut model, "Start");
    model.deliver_pending();
    let mut busy = model.current().expect("a session").clone();
    busy.status = crate::types::SessionStatus::Running;
    model.apply_event("sessions", &json!({"sessions": [busy]}));
    let grid = |model: &Model, size: (u16, u16), queued: &[&str]| {
        let dock = [&["⠋ Working (0s · Esc to interrupt)"], queued].concat();
        Grid {
            size,
            transcript: &["› Start"],
            blank_rows: usize::from(size.1) - 7 - dock.len(),
            dock: &dock,
            composer: COMPOSER_HINT,
            footer: (SESSION_FOOTER, "running · Ctrl-E expand · ? help"),
        }
        .assert(model);
    };
    send(&mut model, "Also check the notes");
    send(&mut model, "資料を確認\nand more");
    let first = "↳ queued for next step: Also check the notes";
    let second = "↳ queued for next step: 資 料 を 確 認 …";
    for size in [WIDE, NARROW] {
        grid(&model, size, &[first, second]);
    }
    send(&mut model, &"word ".repeat(20));
    let long = |words: &str| format!("↳ queued for next step: {words}…");
    let wide = long(&format!("{}{}", "word ".repeat(15), ""));
    let narrow = long(&format!("{}w", "word ".repeat(10)));
    grid(&model, WIDE, &[first, second, &wide]);
    grid(&model, NARROW, &[first, second, &narrow]);
    send(&mut model, "last");
    for size in [WIDE, NARROW] {
        grid(&model, size, &[first, second, "  … 2 more queued"]);
    }
}

/// The hint is there only while Up brings the message of the failed turn back.
#[test]
fn retry_grids() {
    let mut model = session("idle");
    model.input = "Try this".into();
    press(&mut model, KeyCode::Enter);
    model.deliver_pending();
    stream(
        &mut model,
        json!({"error": true, "text": "Provider rejected request"}),
    );
    let grid = |model: &Model, hint: &[&str], composer: &str, status: &str| {
        let turn = ["› Try this", "", "✗ Provider rejected request"];
        let transcript = [&turn, hint].concat();
        for (size, rows) in [(WIDE, 24), (NARROW, 18)] {
            Grid {
                size,
                transcript: &transcript,
                blank_rows: rows - transcript.len(),
                dock: &[],
                composer,
                footer: (SESSION_FOOTER, status),
            }
            .assert(model);
        }
    };
    grid(&model, &[], COMPOSER_HINT, "? help");
    let mut failed = model.current().expect("a session").clone();
    failed.status = crate::types::SessionStatus::Error;
    model.apply_event("sessions", &json!({"sessions": [failed]}));
    let hint = ["↑ recalls your last message to retry"];
    grid(&model, &hint, COMPOSER_HINT, "error · ? help");
    press(&mut model, KeyCode::Up);
    grid(&model, &[], "› Try this", "error");
    press(&mut model, KeyCode::Down);
    grid(&model, &hint, COMPOSER_HINT, "error · ? help");
    // Now Up would bring the command back.
    model.input = "/show tool rolling".into();
    press(&mut model, KeyCode::Enter);
    grid(&model, &[], COMPOSER_HINT, "error · ? help");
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
    use ratatui::style::Modifier;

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
            model: None,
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
        let runtime = self.footer.0.trim_end_matches(" · /w");
        let columns = usize::from(width);
        let mut expected = vec![
            format!("eht {} · new session in /w", env!("CARGO_PKG_VERSION")),
            format!("{runtime}    /help commands · eht --continue resumes"),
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
