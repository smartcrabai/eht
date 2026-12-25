//! `/name [args]` for Agent Skills (ADR-0030), from the keys to the fake daemon.

use std::path::Path;

use ratatui::crossterm::event::KeyCode;

use super::steering::Screen;
use super::*;

pub(super) struct Skills {
    pub(super) screen: Screen,
    /// Holds the skill files of jcode's list.
    jcode: tempfile::TempDir,
    /// Stands for `~/.claude/skills`.
    claude: tempfile::TempDir,
}

fn write(root: &Path, name: &str, body: &str) -> PathBuf {
    let path = root.join(name).join("SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let content = format!("---\nname: {name}\ndescription: about {name}\n---\n{body}\n");
    std::fs::write(&path, content).unwrap();
    path
}

impl Skills {
    pub(super) fn new() -> Self {
        let fake = FakeHarness::start();
        let sink = Arc::new(Recorder::default());
        let claude = tempfile::tempdir().unwrap();
        let mut app = EhtApp::new_for_tests_with_client(
            Arc::clone(&sink) as Arc<dyn EventSink>,
            fake.client(),
        );
        Arc::get_mut(&mut app.inner).unwrap().claude_skills = Some(claude.path().to_path_buf());
        Self {
            screen: Screen::on(Arc::new(app), sink, fake),
            jcode: tempfile::tempdir().unwrap(),
            claude,
        }
    }

    /// The screen, and the skill files, which must stay while it is used.
    pub(super) fn into_screen(self) -> (Screen, [tempfile::TempDir; 2]) {
        (self.screen, [self.jcode, self.claude])
    }

    /// Add to what jcode lists.
    pub(super) fn list(&self, name: &str, description: &str, body: &str) -> PathBuf {
        let path = write(self.jcode.path(), name, body);
        lock(&self.screen.fake.state).skills.push((
            name.to_string(),
            description.to_string(),
            path.display().to_string(),
        ));
        path
    }

    /// A `~/.claude/skills` entry that does not load.
    pub(super) fn broken(&self, name: &str) {
        let dir = self.claude.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "no frontmatter").unwrap();
    }

    /// As a skill that was deleted, or that no longer loads.
    pub(super) fn unlist(&self, name: &str) {
        lock(&self.screen.fake.state)
            .skills
            .retain(|(listed, ..)| listed != name);
    }

    /// Type and press Enter; every request is carried out at once.
    fn call(&mut self, line: &str) {
        for c in line.chars() {
            self.screen.press(&[KeyCode::Char(c)]);
        }
        self.screen.press(&[KeyCode::Enter]);
    }

    pub(super) fn reminders(&self) -> Vec<Option<String>> {
        lock(&self.screen.fake.state).reminders.clone()
    }

    fn suggestions(&self) -> Vec<(String, Option<&'static str>, String)> {
        let suggestions = self.screen.model.suggestions();
        suggestions
            .iter()
            .map(|s| (s.word.to_string(), s.scope, s.description.to_string()))
            .collect()
    }

    fn transcript(&self) -> String {
        let entries = self.screen.model.transcript("sdk-session");
        entries
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn settle(&mut self) {
        self.screen.until(Screen::idle);
    }
}

#[test]
fn a_call_sends_the_arguments_with_the_body_and_says_what_was_loaded() {
    let mut skills = Skills::new();
    let path = skills.list("review", "Review a change", "Read the diff.");
    skills.call("/review the last commit");
    skills.screen.fake.finish();
    skills.settle();

    assert_eq!(skills.screen.delivered(), ["/review the last commit"]);
    let reminder = skills.reminders()[0].clone().unwrap();
    assert!(reminder.ends_with("Read the diff."), "{reminder}");
    assert!(!reminder.contains("description:"), "{reminder}");
    assert_eq!(skills.screen.prompts(), ["/review the last commit"]);
    let line = format!("Loaded skill review ({})", path.parent().unwrap().display());
    assert!(
        skills.transcript().contains(&line),
        "{}",
        skills.transcript()
    );
    // Up brings back what was typed.
    skills.screen.press(&[KeyCode::Up]);
    assert_eq!(skills.screen.model.input, "/review the last commit");
}

#[test]
fn a_call_without_arguments_sends_its_name() {
    let mut skills = Skills::new();
    skills.list("review", "d", "body");
    skills.call("/review");
    skills.settle();
    assert_eq!(skills.screen.delivered(), ["/review"]);
    assert!(skills.reminders()[0].is_some());
    // The next message has no skill.
    skills.call("plain");
    skills.settle();
    assert_eq!(skills.reminders()[1], None);
}

#[test]
fn completion_lists_skills_after_commands_by_precedence() {
    let mut skills = Skills::new();
    skills.list("shared", "from jcode", "body");
    skills.list("help", "shadowed by the command", "body");
    skills.list("bad name", "not callable", "body");
    write(skills.claude.path(), "shared", "claude body");
    write(skills.claude.path(), "solo", "claude body");

    skills.screen.press(&[KeyCode::Char('/')]);
    let listed = skills.suggestions();
    let of_skills: Vec<_> = listed
        .iter()
        .filter(|(_, scope, _)| scope.is_some())
        .collect();
    let row =
        |name: &str, description: &str| (name.to_string(), Some("user"), description.to_string());
    assert_eq!(
        of_skills,
        [&row("shared", "from jcode"), &row("solo", "about solo"),]
    );
    assert_eq!(listed.iter().filter(|(name, ..)| name == "help").count(), 1);
    let first_skill = listed.iter().position(|(_, scope, _)| scope.is_some());
    assert_eq!(first_skill, Some(listed.len() - 2), "after the commands");

    // Filtering and Tab work as for commands.
    skills
        .screen
        .press(&[KeyCode::Char('s'), KeyCode::Char('o')]);
    assert_eq!(skills.suggestions(), [row("solo", "about solo")]);
    assert!(skills.screen.rows().contains("[user]  about solo"));
    skills.screen.press(&[KeyCode::Tab]);
    assert_eq!(skills.screen.model.input, "/solo ");
}

#[test]
fn a_skill_typed_in_full_wins_over_a_command_that_starts_like_it() {
    let mut skills = Skills::new();
    skills.list("a", "d", "body");
    skills.screen.press(&[KeyCode::Char('/')]);
    assert_eq!(skills.suggestions()[0].0, "auth");
    skills.screen.press(&[KeyCode::Char('a'), KeyCode::Enter]);
    skills.settle();
    assert_eq!(skills.screen.delivered(), ["/a"]);
}

#[test]
fn the_skills_command_lists_every_skill_and_why_one_is_hidden() {
    let mut skills = Skills::new();
    let path = skills.list("help", "d", "body");
    skills.list("bad\u{1b}[31m name", "d", "body");
    skills.call("/skills");
    let card = skills.transcript();
    let dir = path.parent().unwrap().display();
    assert!(card.contains(&format!("help  [user]  {dir}")), "{card}");
    assert!(card.contains("hidden: the command /help"), "{card}");
    assert!(card.contains("bad name  [user]"), "{card}");
    assert!(card.contains("hidden: not a callable name"), "{card}");
    assert!(!card.contains('\u{1b}'), "{card:?}");
}

#[test]
fn descriptions_are_cleaned_before_they_are_shown() {
    let mut skills = Skills::new();
    skills.list("x", "\u{1b}[2Jone\ntwo\u{7}", "body");
    skills
        .screen
        .press(&[KeyCode::Char('/'), KeyCode::Char('x')]);
    assert_eq!(skills.suggestions()[0].2, "one two");
}

#[test]
fn the_list_is_read_when_a_command_is_started_not_at_each_key() {
    let mut skills = Skills::new();
    let requests = |skills: &mut Skills, c| {
        let action = skills
            .screen
            .model
            .on_key(ratatui::crossterm::event::KeyEvent::from(KeyCode::Char(c)));
        action.is_some()
    };
    assert!(requests(&mut skills, '/'));
    assert!(!requests(&mut skills, 'a'));
    assert!(!requests(&mut skills, 'b'));
    assert!(!requests(&mut skills, ' '));
    skills.screen.model.input.clear();
    assert!(requests(&mut skills, '/'));
}

#[test]
fn a_deleted_skill_is_not_sent_and_the_line_comes_back() {
    let mut skills = Skills::new();
    skills.list("gone", "d", "body");
    skills.screen.press(&[KeyCode::Char('/')]);
    skills.unlist("gone");
    for c in "gone now".chars() {
        skills.screen.press(&[KeyCode::Char(c)]);
    }
    skills.screen.press(&[KeyCode::Enter]);
    skills.settle();
    assert_eq!(skills.screen.delivered(), Vec::<String>::new());
    assert_eq!(skills.screen.model.input, "/gone now");
    assert_eq!(skills.screen.model.pending().count(), 0);
    let transcript = skills.transcript();
    assert!(transcript.contains("/gone was not sent"), "{transcript}");
}

#[test]
fn an_oversize_body_is_not_sent_and_says_why() {
    let mut skills = Skills::new();
    skills.list("big", "d", &"x".repeat(crate::skills::MAX_BODY_BYTES + 1));
    skills.call("/big");
    skills.settle();
    assert_eq!(skills.screen.delivered(), Vec::<String>::new());
    let transcript = skills.transcript();
    assert!(transcript.contains("256 KiB"), "{transcript}");
}

#[test]
fn a_call_during_a_turn_waits_in_the_queue_for_a_turn_of_its_own() {
    let mut skills = Skills::new();
    skills.list("review", "d", "body");
    skills.call("hold");
    skills
        .screen
        .until(|screen| screen.rows().contains("waiting"));
    skills.call("/review later");
    skills.call("after it");
    assert!(skills.screen.held().is_empty(), "a call cannot be steered");
    assert_eq!(skills.screen.app_inputs(), ["/review later", "after it"]);

    skills.screen.fake.finish();
    skills.screen.until(|screen| screen.delivered().len() == 3);
    skills.settle();
    assert_eq!(
        skills.screen.delivered(),
        ["hold", "/review later", "after it"]
    );
    let reminders = skills.reminders();
    // `after it` joined the call's turn, or followed it: no body went with it.
    assert_eq!(reminders.iter().filter(|r| r.is_some()).count(), 1);
    assert!(reminders[1].as_ref().unwrap().ends_with("body"));
    assert_eq!(
        skills.screen.prompts(),
        ["hold", "/review later", "after it"]
    );
}

#[test]
fn a_queued_call_of_a_skill_that_vanished_is_not_sent() {
    let mut skills = Skills::new();
    skills.list("review", "d", "body");
    skills.call("hold");
    skills
        .screen
        .until(|screen| screen.rows().contains("waiting"));
    skills.call("/review");
    skills.call("after it");
    skills.unlist("review");
    skills.screen.fake.finish();
    skills.screen.until(|screen| screen.delivered().len() == 2);
    assert_eq!(skills.screen.delivered(), ["hold", "after it"]);
    assert_eq!(skills.reminders(), [None, None]);
    skills.screen.sync();
    assert_eq!(skills.screen.model.input, "/review");
}

#[test]
fn a_busy_jcode_is_asked_again_before_a_call() {
    let mut skills = Skills::new();
    skills.list("review", "d", "body");
    skills.screen.press(&[KeyCode::Char('/')]);
    lock(&skills.screen.fake.state).busy_skill_lists = 3;
    for c in "review".chars() {
        skills.screen.press(&[KeyCode::Char(c)]);
    }
    skills.screen.press(&[KeyCode::Enter]);
    skills.settle();
    assert_eq!(skills.screen.delivered(), ["/review"]);
}

#[test]
fn completion_keeps_the_last_list_while_jcode_is_busy() {
    let mut skills = Skills::new();
    skills.list("review", "d", "body");
    skills.screen.press(&[KeyCode::Char('/')]);
    skills.screen.model.input.clear();
    lock(&skills.screen.fake.state).busy_skill_lists = 1;
    skills.screen.press(&[
        KeyCode::Char('/'),
        KeyCode::Char('r'),
        KeyCode::Char('e'),
        KeyCode::Char('v'),
    ]);
    assert_eq!(skills.suggestions()[0].0, "review");
}

#[test]
fn an_unknown_command_stays_unknown() {
    let mut skills = Skills::new();
    skills.call("/nothing here");
    assert_eq!(skills.screen.delivered(), Vec::<String>::new());
    assert_eq!(skills.screen.model.pending().count(), 0);
    let transcript = skills.transcript();
    assert!(
        transcript.contains("Unknown command /nothing"),
        "{transcript}"
    );
}

/// `--continue` shows the typed line; it is only shown, never run again.
#[test]
fn a_restored_call_is_shown_as_typed_and_not_run_again() {
    let mut skills = Skills::new();
    skills.list("review", "d", "body");
    skills.screen.model.apply_event(
        "history",
        &json!({"sessionRef": "sdk-session", "events": [
            ["prompt", {"sessionRef": "sdk-session", "text": "/review the last commit"}],
        ]}),
    );
    skills.screen.sync();
    assert_eq!(skills.screen.prompts(), ["/review the last commit"]);
    assert_eq!(skills.screen.model.input, "");
    assert_eq!(skills.screen.model.pending().count(), 0);
    assert_eq!(skills.screen.delivered(), Vec::<String>::new());
}

#[test]
fn a_skill_name_is_not_a_magic_word() {
    let mut skills = Skills::new();
    skills.list("ultracode-notes", "d", "body");
    skills.call("/ultracode-notes today");
    skills.settle();
    assert_eq!(skills.screen.delivered(), ["/ultracode-notes today"]);
    skills.call("/ultracode-notes ultracode");
    skills.settle();
    let sent = skills.screen.delivered().pop().unwrap();
    assert!(sent.starts_with("The user invoked ultracode."), "{sent}");
    assert!(sent.ends_with("/ultracode-notes ultracode"), "{sent}");
}
