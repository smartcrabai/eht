//! The scenes. Each says in one line what would break it.

use libtest_mimic::Trial;
use serde_json::{Value, json};

use crate::model::{Gate, MODELS, Reply};
use crate::proxy::Refusable;
use crate::sandbox::Sandbox;
use crate::term::{CTRL_D, DOWN, ENTER, ESC, Term, lines, poll_until};
use crate::{guard, mcp};

const SIZE: (u16, u16) = (100, 30);

/// jcode's refusal, as eht shows it.
const BUSY: &str = "Session is busy";

macro_rules! scenes {
    ($($name:ident),* $(,)?) => {
        pub fn all() -> Vec<Trial> {
            vec![$(Trial::test(stringify!($name), || { $name(); Ok(()) })),*]
        }
    };
}

scenes![
    nothing_reaches_outside,
    a_folder_is_trusted_before_anything_starts,
    a_reply_streams_into_the_transcript,
    a_workflow_runs_only_when_allowed,
    every_workflow_run_has_one_card,
    a_workflow_card_is_single_when_its_request_comes_first,
    a_stopped_approval_leaves_one_card_with_the_reason,
    a_second_run_keeps_its_card_when_the_first_is_late_to_finish,
    a_run_after_batch_keeps_one_card_when_batch_is_late_to_finish,
    esc_stops_the_turn,
    model_list_filters_and_selects,
    model_list_opens_after_a_failed_turn,
    model_list_opens_while_jcode_still_holds_the_session,
    a_prompt_waits_while_jcode_holds_the_session,
    a_session_that_stays_busy_is_still_reported,
    mcp_opens_while_jcode_holds_the_session,
    continue_restores_the_conversation,
    mcp_screen_lists_and_tests_a_server,
    a_finished_background_command_wakes_the_model,
    narrow_and_wide_terminals,
    quitting_restores_the_terminal,
];

/// One exchange: what proves that a Session works.
fn exchange(sandbox: &Sandbox, term: &mut Term, prompt: &'static str, reply: &'static [&str]) {
    sandbox.model.on(prompt, Reply::Text(reply));
    term.submit(prompt);
    term.wait_for_text(reply.last().expect("a reply").trim());
    term.wait_idle();
}

/// `/name` with nothing after it opens the list of its arguments.
fn open_list(term: &mut Term, command: &str) {
    term.send(command);
    term.wait_for_text(&format!("› {command}"));
    term.send(ENTER);
}

/// Open `/mcp` once: jcode's answer about the tools shows with it.
fn open_mcp(term: &mut Term) {
    open_list(term, "/mcp");
    term.wait_for("jcode's answer about the server", |screen| {
        lines(screen).iter().any(|line| line.contains(BUSY))
            || list_rows(screen)
                .iter()
                .any(|row| row.contains("demo") && row.contains("connected · 1 tool"))
    });
    assert!(!term.text().contains(BUSY), "{}", term.text());
}

/// The rows of the list that is open below the transcript.
fn list_rows(screen: &vt100::Screen) -> Vec<String> {
    let lines = lines(screen);
    let end = lines.iter().position(|line| line.starts_with("↑↓ "));
    let start = end.and_then(|end| lines[..end].iter().rposition(|line| line.starts_with('/')));
    match (start, end) {
        (Some(start), Some(end)) => lines[start + 1..end].to_vec(),
        _ => Vec::new(),
    }
}

// Breaks when: the sandbox lets a test, eht or jcode's tools reach another host.
fn nothing_reaches_outside() {
    guard::check().expect("sandbox");
    let sandbox = Sandbox::new();
    // In a script: jcode refuses a `/dev/tcp` command of its own accord.
    sandbox.write(
        "ws/probe.sh",
        &format!(
            "exec 3<>/dev/tcp/{}/{}\n",
            guard::OUTSIDE.ip(),
            guard::OUTSIDE.port()
        ),
    );
    sandbox.model.on(
        "try the outside",
        Reply::Tool("bash", json!({"command": "bash probe.sh 2>&1 || true"})),
    );
    sandbox
        .model
        .on("probe.sh: ", Reply::Text(&["There is no way out."]));
    let mut term = sandbox.open(SIZE);
    term.submit("try the outside");
    term.wait_for_text("There is no way out.");
    let requests = sandbox.model.requests();
    let result = requests.last().expect("a tool result").last();
    let refused = if cfg!(target_os = "macos") {
        "Operation not permitted"
    } else {
        "Network is unreachable"
    };
    assert!(result.contains(refused), "{result}");
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: eht starts a folder's commands without asking, or forgets the answer.
fn a_folder_is_trusted_before_anything_starts() {
    let sandbox = Sandbox::new();
    // By a link, so that the prompt shows no path of the machine.
    let server = sandbox.root().join("fake-mcp");
    std::os::unix::fs::symlink(std::env::current_exe().expect("test binary"), &server)
        .expect("link the server");
    sandbox.write(
        "ws/.jcode/mcp.json",
        &json!({"mcpServers": {"from-folder": {"command": server, "args": [mcp::FLAG]}}})
            .to_string(),
    );
    let workspace = sandbox.workspace();
    let workspace = workspace.to_str().expect("utf-8 path");

    let mut term = sandbox.start_eht(&[workspace], SIZE);
    term.wait_for_text("Trust this folder? [y/N]");
    term.shot("trust-prompt");
    term.send("n\r");
    assert_ne!(term.wait_exit(), 0, "a refused folder was opened");
    let started = sandbox.processes();
    assert!(started.is_empty(), "started without trust: {started:#?}");

    let mut term = sandbox.start_eht(&[workspace], SIZE);
    term.wait_for_text("Trust this folder? [y/N]");
    term.send("y\r");
    term.wait_ready();
    term.wait_for_text("new session in");
    term.shot("trust-opened");
    term.quit();

    let mut term = sandbox.open(SIZE);
    assert!(!term.text().contains("Trust this folder?"), "asked again");
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: a prompt does not reach the model, or its reply is not shown while it streams.
fn a_reply_streams_into_the_transcript() {
    let sandbox = Sandbox::new();
    let gate = Gate::default();
    sandbox.model.on(
        "say hello",
        Reply::Held {
            head: &["Hello! The first half is here, "],
            tail: &[
                "and the second half.\n\n",
                "**Bold**, `code`, 日本語の全角文字, and an emoji: 🎉",
            ],
            gate: gate.clone(),
        },
    );
    let mut term = sandbox.open(SIZE);
    term.submit("say hello");
    term.wait_for_text("The first half is here,");
    term.wait_for_text("Esc to interrupt");
    assert!(!term.text().contains("second half"), "{}", term.text());
    term.shot("chat-streaming");
    gate.release();
    term.wait_for_text("and the second half.");
    term.wait_for_text("日本語の全角文字, and an emoji: 🎉");
    term.wait_idle();
    term.wait_footer(&[MODELS[0], "? help"]);
    term.shot("chat-done");
    term.quit();
    sandbox.model.assert_done();
}

/// The states of the tool cards of `name` on the screen, one entry per card.
fn cards(term: &Term, name: &str) -> Vec<String> {
    let title = format!("● {name} · ");
    term.text()
        .lines()
        .filter_map(|line| line.strip_prefix(&title))
        .map(|state| state.split(' ').next().unwrap_or_default().to_string())
        .collect()
}

// Breaks when: a workflow runs without approval, a refusal or approval is lost,
// or one run shows as two cards.
//
// jcode's API bridge never sends a permission request, so its built-in tools run
// unasked; what eht itself asks about is what is tested here.
fn a_workflow_runs_only_when_allowed() {
    const SCRIPT: &str = "export const meta = {\"name\": \"demo\", \"description\": \"Say hi once\"};\n\
                          return await agent('greet from the child');";
    let sandbox = Sandbox::new();
    let call = || Reply::Tool("eht_workflow", json!({"script": SCRIPT}));
    sandbox.model.on("run it once", call());
    sandbox
        .model
        .on("declined", Reply::Text(&["Understood, I will not run it."]));
    sandbox.model.on("run it twice", call());
    sandbox.model.on(
        "greet from the child",
        Reply::Text(&["Hi from the child agent."]),
    );
    sandbox.model.on(
        "Hi from the child",
        Reply::Text(&["The workflow has finished."]),
    );

    let mut term = sandbox.open(SIZE);
    term.submit("run it once");
    term.wait_for_text("Run workflow 'demo' (Say hi once)?");
    term.wait_for_text("› 1. Yes");
    term.shot("approval-asked");
    assert_eq!(cards(&term, "eht_workflow"), ["running"], "{}", term.text());
    for row in ["› 2.", "› 3.", "› 4. No"] {
        term.send(DOWN);
        term.wait_for_text(row);
    }
    term.send(ENTER);
    term.wait_for_text("Understood, I will not run it.");
    term.wait_idle();
    let child_ran = |sandbox: &Sandbox| {
        sandbox.model.requests().iter().any(|request| {
            request.last().contains("greet from the child") && !request.last().contains("declined")
        })
    };
    assert!(!child_ran(&sandbox), "a refused workflow ran");
    term.shot("approval-denied");

    assert_eq!(cards(&term, "eht_workflow"), ["done"], "{}", term.text());

    term.submit("run it twice");
    term.wait_for_text("› 1. Yes");
    assert_eq!(
        cards(&term, "eht_workflow"),
        ["done", "running"],
        "{}",
        term.text()
    );
    term.send(ENTER);
    term.wait_for_text("The workflow has finished.");
    term.wait_idle();
    assert!(child_ran(&sandbox), "an allowed workflow did not run");
    term.shot("approval-allowed");
    assert_eq!(
        cards(&term, "eht_workflow"),
        ["done", "done"],
        "{}",
        term.text()
    );
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: two runs of one turn share a card, or a run that `batch` makes,
// for which jcode sends no card of its own, shows none.
fn every_workflow_run_has_one_card() {
    three_workflow_runs(&Sandbox::new(), "workflow-cards");
}

// Breaks when: a run shows two cards because jcode asks for it before its
// events about the call, which jcode can do at any time.
fn a_workflow_card_is_single_when_its_request_comes_first() {
    let mut sandbox = Sandbox::new();
    let faults = sandbox.through_proxy();
    faults.overtake_tool_events();
    three_workflow_runs(&sandbox, "workflow-cards-overtaken");
    assert_eq!(faults.overtaken(), 3, "never met");
}

// Breaks when: the one card of a run that was stopped while eht asked about it
// does not say what eht answered jcode.
fn a_stopped_approval_leaves_one_card_with_the_reason() {
    const SCRIPT: &str = "export const meta = {\"name\": \"demo\", \"description\": \"Wait\"};\n\
                          return 1;";
    let sandbox = Sandbox::new();
    sandbox.model.on(
        "run it",
        Reply::Tool("eht_workflow", json!({"script": SCRIPT})),
    );
    let mut term = sandbox.open(SIZE);
    term.submit("run it");
    term.wait_for_text("› 1. Yes");
    // To the message box, where Esc stops the turn.
    term.send("\t");
    term.wait_for_text("› Message eht");
    term.send(ESC);
    term.wait_for_text("nterrupted");
    term.wait_idle();
    term.shot("approval-stopped");
    assert_eq!(cards(&term, "eht_workflow"), ["failed"], "{}", term.text());
    assert!(
        term.text().contains("eht_question: cancelled"),
        "{}",
        term.text()
    );
    term.quit();
    // No `assert_done`: whether jcode still sends the model the cancelled
    // result before the stop reaches its turn depends on timing.
}

/// The arguments of a workflow that only returns `result`.
fn returning(result: &str) -> Value {
    json!({"script": format!(
        "export const meta = {{\"name\": \"demo\", \"description\": \"Return\"}};\n\
         return '{result}';"
    )})
}

/// Allow the workflow that eht asks about, and wait for the question to close.
fn allow(term: &mut Term) {
    term.wait_for_text("› 1. Yes");
    term.send(ENTER);
    term.wait_for("the answered question to close", |screen| {
        !lines(screen).iter().any(|line| line.contains("› 1. Yes"))
    });
}

// Breaks when: the request for a second run arrives before jcode's `ToolDone`
// of the first, and eht reports the second on the first one's card.
fn a_second_run_keeps_its_card_when_the_first_is_late_to_finish() {
    let mut sandbox = Sandbox::new();
    let faults = sandbox.through_proxy();
    faults.delay_first_tool_done();
    sandbox.model.on(
        "run both",
        Reply::Tools(vec![
            ("eht_workflow", returning("alpha")),
            ("eht_workflow", returning("beta")),
        ]),
    );
    let mut term = sandbox.open(SIZE);
    term.submit("run both");
    allow(&mut term);
    // Stop the turn at the second question: only eht knows why that run failed.
    term.wait_for_text("› 1. Yes");
    term.send("\t");
    term.wait_for_text("› Message eht");
    term.send(ESC);
    term.wait_for_text("nterrupted");
    term.wait_idle();
    term.shot("second-run-late-done");
    assert_eq!(faults.delayed(), 1, "never met");
    assert_eq!(
        cards(&term, "eht_workflow"),
        ["done", "failed"],
        "{}",
        term.text()
    );
    assert!(
        term.text().contains("eht_question: cancelled"),
        "{}",
        term.text()
    );
    term.quit();
    // No `assert_done`: see the scene about one stopped approval.
}

// Breaks when: the request for a run arrives before jcode's `ToolDone` of a
// `batch` before it, and eht takes the run for one that `batch` makes.
fn a_run_after_batch_keeps_one_card_when_batch_is_late_to_finish() {
    let mut sandbox = Sandbox::new();
    let faults = sandbox.through_proxy();
    faults.delay_first_tool_done();
    sandbox.model.on(
        "run both",
        Reply::Tools(vec![
            (
                "batch",
                json!({"tool_calls": [
                    {"tool": "eht_workflow", "parameters": returning("alpha")},
                ]}),
            ),
            ("eht_workflow", returning("beta")),
        ]),
    );
    sandbox.model.on("beta", Reply::Text(&["Both have run."]));
    let mut term = sandbox.open((SIZE.0, 50));
    term.submit("run both");
    allow(&mut term);
    allow(&mut term);
    term.wait_for_text("Both have run.");
    term.wait_idle();
    term.shot("run-after-batch");
    assert_eq!(faults.delayed(), 1, "never met");
    assert_eq!(
        cards(&term, "eht_workflow"),
        ["done", "done"],
        "{}",
        term.text()
    );
    term.quit();
    sandbox.model.assert_done();
}

/// Two runs that the model asks for one after the other, and a third by `batch`.
fn three_workflow_runs(sandbox: &Sandbox, shot: &str) {
    let script = |result: &str| {
        format!(
            "export const meta = {{\"name\": \"demo\", \"description\": \"Return\"}};\n\
             return '{result}';"
        )
    };
    let call = |result| Reply::Tool("eht_workflow", json!({"script": script(result)}));
    sandbox.model.on("run three of them", call("alpha-result"));
    sandbox.model.on("alpha-result", call("beta-result"));
    sandbox.model.on(
        "beta-result",
        Reply::Tool(
            "batch",
            json!({"tool_calls": [
                {"tool": "eht_workflow", "parameters": {"script": script("gamma-result")}},
            ]}),
        ),
    );
    sandbox
        .model
        .on("gamma-result", Reply::Text(&["All three have run."]));

    let mut term = sandbox.open((SIZE.0, 50));
    term.submit("run three of them");
    for running in [1, 2, 3] {
        term.wait_for_text("› 1. Yes");
        let states = cards(&term, "eht_workflow");
        assert_eq!(states.len(), running, "{}", term.text());
        assert_eq!(states.last().unwrap(), "running", "{}", term.text());
        term.send(ENTER);
        term.wait_for("the answered question to close", |screen| {
            !lines(screen).iter().any(|line| line.contains("› 1. Yes"))
        });
    }
    term.wait_for_text("All three have run.");
    term.wait_idle();
    term.shot(shot);
    assert_eq!(
        cards(&term, "eht_workflow"),
        ["done", "done", "done"],
        "{}",
        term.text()
    );
    assert_eq!(cards(&term, "batch"), ["done"], "{}", term.text());
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: Esc does not cancel the request, or leaves the Session unusable.
fn esc_stops_the_turn() {
    let sandbox = Sandbox::new();
    let gate = Gate::default();
    sandbox.model.on(
        "take your time",
        Reply::Held {
            head: &["Thinking about it"],
            tail: &[" and never finishing."],
            gate: gate.clone(),
        },
    );
    let mut term = sandbox.open(SIZE);
    term.submit("take your time");
    term.wait_for_text("Thinking about it");
    term.wait_for_text("Esc to interrupt");
    term.send(ESC);
    term.wait_footer(&["Interrupted"]);
    gate.wait_dropped();
    term.shot("esc-interrupted");
    exchange(&sandbox, &mut term, "are you there", &["Yes, still here."]);
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: /model misses the profile's models, filtering fails, or the choice is not used.
fn model_list_filters_and_selects() {
    let sandbox = Sandbox::new();
    let mut term = sandbox.open(SIZE);
    exchange(
        &sandbox,
        &mut term,
        "first turn",
        &["The first model answers."],
    );
    open_list(&mut term, "/model");
    term.wait_for("both models", |screen| {
        let rows = list_rows(screen).join("\n");
        MODELS.iter().all(|model| rows.contains(model))
    });
    term.shot("model-list");
    term.send("beta");
    term.wait_for("only beta", |screen| {
        let rows = list_rows(screen);
        !rows.is_empty() && rows.iter().all(|row| row.contains(MODELS[1]))
    });
    term.shot("model-filtered");
    term.send(ENTER);
    term.wait_footer(&[MODELS[1]]);
    exchange(
        &sandbox,
        &mut term,
        "second turn",
        &["The second model answers."],
    );
    let requests = sandbox.model.requests();
    assert_eq!(requests.last().expect("a request").model, MODELS[1]);
    term.quit();
    sandbox.model.assert_done();
}

fn fail_a_turn(sandbox: &Sandbox, term: &mut Term, status: u16, message: &str) {
    sandbox.model.on(
        "this one fails",
        Reply::Error(
            status,
            json!({"error": {"message": message, "type": "insufficient_quota"}}),
        ),
    );
    term.submit("this one fails");
    term.wait_for_text("turn stopped");
    term.wait_for_text(message);
    term.wait_footer(&["error"]);
}

/// `/model` shows its list, not an error.
fn model_list_opens(term: &mut Term) {
    open_list(term, "/model");
    term.wait_for("the model list or an error", |screen| {
        let text = lines(screen).join("\n");
        !list_rows(screen).is_empty()
            || text.contains("runtime owner")
            || text.contains("attach_session")
    });
    term.wait_for("both models in the list", |screen| {
        let rows = list_rows(screen).join("\n");
        MODELS.iter().all(|model| rows.contains(model))
    });
}

// Breaks when: a rate limit or a rejected login is not shown, or /model fails afterwards.
fn model_list_opens_after_a_failed_turn() {
    for (status, message, shot) in [
        (429, "You exceeded your current quota", "model-after-quota"),
        (401, "Invalid API key provided", "model-after-auth-error"),
    ] {
        let sandbox = Sandbox::new();
        let mut term = sandbox.open(SIZE);
        exchange(&sandbox, &mut term, "first turn", &["All is well."]);
        fail_a_turn(&sandbox, &mut term, status, message);
        model_list_opens(&mut term);
        term.shot(shot);
        term.send(ESC);
        term.wait_for("the list to close", |screen| list_rows(screen).is_empty());
        term.quit();
        sandbox.model.assert_done();
    }
}

// Breaks when: eht gives up on an attach that jcode refuses right after a failed turn (#45).
fn model_list_opens_while_jcode_still_holds_the_session() {
    let mut sandbox = Sandbox::new();
    let faults = sandbox.through_proxy();
    let mut term = sandbox.open(SIZE);
    exchange(&sandbox, &mut term, "first turn", &["All is well."]);
    fail_a_turn(&sandbox, &mut term, 429, "You exceeded your current quota");
    // As many as typing /model attaches without the fix, and one more.
    faults.refuse(Refusable::AttachSession, 3);
    model_list_opens(&mut term);
    assert_eq!(
        faults.refused(Refusable::AttachSession),
        3,
        "the refusals were never met"
    );
    term.quit();
    sandbox.model.assert_done();
}

/// How often the model was asked for `prompt` as the newest message.
fn asked(sandbox: &Sandbox, prompt: &str) -> usize {
    sandbox
        .model
        .requests()
        .iter()
        .filter(|request| request.last().contains(prompt))
        .count()
}

// Breaks when: eht gives up on the tools of the next turn while jcode still
// holds the Session, or sends that prompt twice or out of order.
fn a_prompt_waits_while_jcode_holds_the_session() {
    const PROMPT: &str = "the second prompt";
    let mut sandbox = Sandbox::new();
    let faults = sandbox.through_proxy();
    let mut term = sandbox.open(SIZE);
    exchange(&sandbox, &mut term, "first turn", &["All is well."]);
    faults.refuse(Refusable::ListTools, 3);
    sandbox.model.on(PROMPT, Reply::Text(&["Taken."]));
    term.submit(PROMPT);
    term.wait_for("the reply or a refusal", |screen| {
        let text = lines(screen).join("\n");
        text.contains("Taken.") || text.contains(BUSY)
    });
    assert!(!term.text().contains(BUSY), "{}", term.text());
    term.wait_idle();
    assert_eq!(faults.refused(Refusable::ListTools), 3, "never met");
    assert_eq!(asked(&sandbox, PROMPT), 1);
    let screen = term.text();
    let first = screen.find("› first turn").expect("the first prompt");
    assert!(first < screen.find(PROMPT).expect("the second"), "{screen}");
    term.shot("prompt-held");
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: a Session that stays busy is not reported, its prompt is sent
// all the same, or the draft is lost. jcode refuses `configure_tools` only
// while a turn runs, so that refusal is not asked again at all.
fn a_session_that_stays_busy_is_still_reported() {
    for request in [Refusable::ConfigureTools, Refusable::ListTools] {
        let mut sandbox = Sandbox::new();
        let faults = sandbox.through_proxy();
        let mut term = sandbox.open(SIZE);
        exchange(&sandbox, &mut term, "first turn", &["All is well."]);
        faults.refuse(request, usize::MAX);
        term.submit("never taken");
        term.wait_for_text("✗ internal: Session is busy");
        term.wait_for_text("› never taken");
        term.wait_idle();
        assert_eq!(asked(&sandbox, "never taken"), 0);
        if request == Refusable::ConfigureTools {
            assert_eq!(faults.refused(request), 1, "asked again");
        }
        // Ctrl-C clears the draft, so that Ctrl-D quits.
        term.send("\x03");
        term.wait_for_text("› Message eht");
        term.quit();
        sandbox.model.assert_done();
    }
}

// Breaks when: /mcp shows jcode's refusal although jcode holds the Session only
// for a moment.
fn mcp_opens_while_jcode_holds_the_session() {
    let mut sandbox = Sandbox::new();
    configure_demo_server(&sandbox);
    let faults = sandbox.through_proxy();
    let mut term = sandbox.open(SIZE);
    exchange(&sandbox, &mut term, "first turn", &["Ready."]);
    faults.refuse(Refusable::AttachBusySession, 3);
    faults.refuse(Refusable::ListTools, 3);
    open_mcp(&mut term);
    assert_eq!(faults.refused(Refusable::AttachBusySession), 3, "never met");
    assert_eq!(faults.refused(Refusable::ListTools), 3, "never met");
    term.shot("mcp-held");
    term.send(ESC);
    term.wait_for("the list to close", |screen| list_rows(screen).is_empty());
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: --continue loses the transcript or the model loses the history.
fn continue_restores_the_conversation() {
    let sandbox = Sandbox::new();
    let mut term = sandbox.open(SIZE);
    exchange(
        &sandbox,
        &mut term,
        "remember the heron",
        &["I will remember it."],
    );
    term.quit();

    let workspace = sandbox.workspace();
    let workspace = workspace.to_str().expect("utf-8 path");
    let mut term = sandbox.start_eht(&[workspace, "--continue"], SIZE);
    term.wait_ready();
    term.wait_for_text("resumed session");
    term.wait_for_text("› remember the heron");
    term.wait_for_text("I will remember it.");
    term.shot("resumed");
    exchange(&sandbox, &mut term, "which bird", &["The heron."]);
    let requests = sandbox.model.requests();
    let history = &requests.last().expect("a request").messages;
    assert!(
        history
            .iter()
            .any(|message| message.contains("I will remember it.")),
        "{history:#?}"
    );
    term.quit();
    sandbox.model.assert_done();
}

fn configure_demo_server(sandbox: &Sandbox) {
    let server = std::env::current_exe().expect("test binary");
    sandbox.write(
        "home/.jcode/mcp.json",
        &json!({"mcpServers": {"demo": {"command": server, "args": [mcp::FLAG]}}}).to_string(),
    );
}

// Breaks when: /mcp does not list a configured server, or cannot connect to it.
fn mcp_screen_lists_and_tests_a_server() {
    let sandbox = Sandbox::new();
    configure_demo_server(&sandbox);
    let mut term = sandbox.open(SIZE);
    // A turn first, so that the Session is one with a history.
    exchange(&sandbox, &mut term, "first turn", &["Ready."]);
    open_mcp(&mut term);
    term.shot("mcp-list");
    term.send(ENTER);
    term.wait_for_text("test · connect once and list its tools");
    term.send(ENTER);
    term.wait_for_text("echo");
    term.shot("mcp-test");
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: a turn that jcode starts on its own is not shown (before 0.6.0 it was not).
fn a_finished_background_command_wakes_the_model() {
    let sandbox = Sandbox::new();
    let fifo = sandbox.workspace().join("build-done");
    let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).expect("path");
    // SAFETY: a valid C string.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    sandbox.model.on(
        "build in the background",
        Reply::Tool(
            "bash",
            json!({
                "command": "read -r line < build-done; echo \"$line\"",
                "run_in_background": true,
                "notify": true,
                "wake": true,
            }),
        ),
    );
    sandbox.model.on(
        "Command started in background",
        Reply::Text(&["The build is running."]),
    );
    sandbox.model.on(
        "background task for this session just finished",
        Reply::Text(&["The build has finished."]),
    );

    let mut term = sandbox.open(SIZE);
    term.submit("build in the background");
    term.wait_for_text("The build is running.");
    term.wait_idle();
    assert!(!term.text().contains("woken by jcode"));
    term.shot("background-running");
    // Opening for writing succeeds once the command reads.
    poll_until("the command reads", || {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .and_then(|mut pipe| pipe.write_all(b"built\n"))
            .is_ok()
    });
    term.wait_for_text("woken by jcode");
    term.wait_for_text("The build has finished.");
    term.wait_idle();
    term.shot("background-woken");
    term.quit();
    sandbox.model.assert_done();
}

/// The screen as one line, so that wrapped text reads as written.
fn unwrapped(screen: &vt100::Screen) -> String {
    let text = lines(screen).join(" ");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Breaks when: text is cut off or the footer loses the mode on a narrow or wide terminal.
fn narrow_and_wide_terminals() {
    const REPLY: &str = "This reply is long enough to wrap over several lines of a narrow terminal, \
                         and its last words are: the very end.";
    let sandbox = Sandbox::new();
    sandbox.model.on("wrap this", Reply::Text(&[REPLY]));
    let mut term = sandbox.open((46, 20));
    term.submit("wrap this");
    term.wait_for("the whole reply, wrapped", |screen| {
        unwrapped(screen).contains(REPLY)
    });
    term.wait_footer(&["inter", "? help"]);
    term.shot("narrow");
    let heading = |term: &Term| term.with_screen(|screen| lines(screen)[1].clone());
    assert_eq!(
        heading(&term),
        format!("{} · default effort    /help commands", MODELS[0])
    );
    term.resize(160, 40);
    term.wait_for("the reply on one wide line", |screen| {
        lines(screen).iter().any(|line| line.contains(REPLY))
    });
    term.wait_footer(&["interactive", "? help"]);
    term.shot("wide");
    assert_eq!(
        heading(&term),
        format!(
            "{} · default effort    /help commands · eht --continue resumes",
            MODELS[0]
        )
    );
    term.quit();
    sandbox.model.assert_done();
}

// Breaks when: quitting leaves raw mode, the alternate screen, mouse capture or other modes on.
fn quitting_restores_the_terminal() {
    let sandbox = Sandbox::new();
    let script = "stty -g > \"$1/before\"; \"$0\" \"$1\"; echo \"eht exited with $?\"; \
                  stty -g > \"$1/after\"";
    let command: Vec<std::ffi::OsString> = vec![
        "/bin/sh".into(),
        "-c".into(),
        script.into(),
        std::env::var_os("EHT_E2E_BIN").map_or_else(
            || env!("CARGO_BIN_EXE_eht").into(),
            |path| {
                std::path::absolute(path)
                    .expect("EHT_E2E_BIN")
                    .into_os_string()
            },
        ),
        sandbox.workspace().into_os_string(),
    ];
    let mut term = Term::start(&sandbox, &command, SIZE);
    term.wait_ready();
    // While it runs the modes are on, so that "off" below means something.
    term.with_screen(|screen| {
        assert!(screen.alternate_screen(), "no alternate screen");
        assert!(screen.bracketed_paste(), "no bracketed paste");
        assert_ne!(screen.mouse_protocol_mode(), vt100::MouseProtocolMode::None);
    });
    term.send(CTRL_D);
    assert_eq!(term.wait_exit(), 0);
    term.wait_for_text("eht exited with 0");
    term.with_screen(|screen| {
        assert!(!screen.alternate_screen(), "alternate screen left on");
        assert!(!screen.bracketed_paste(), "bracketed paste left on");
        assert!(!screen.hide_cursor(), "cursor left hidden");
        assert_eq!(screen.mouse_protocol_mode(), vt100::MouseProtocolMode::None);
    });
    // The keyboard protocol has no state in the emulator: pushed, then popped.
    let raw = String::from_utf8_lossy(&term.raw()).into_owned();
    let pushed = raw.rfind("\x1b[>1u").expect("keyboard protocol pushed");
    assert!(
        raw[pushed..].contains("\x1b[<1u"),
        "keyboard protocol not popped"
    );
    let stty =
        |name: &str| std::fs::read_to_string(sandbox.workspace().join(name)).expect("stty output");
    assert_eq!(stty("before"), stty("after"), "terminal settings changed");
    term.shot("after-quit");
}
