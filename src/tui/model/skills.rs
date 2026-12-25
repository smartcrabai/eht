//! Skills behind `/`: the list for completion, and `/skills` (ADR-0030).

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::Value;

use super::{Action, EntryKind, Model, Query, Suggestion, login};
use crate::skills::{Skill, clean, is_callable};

/// The skills of one Session, as last received.
#[derive(Debug, Default)]
pub(super) struct Cache {
    session_id: String,
    /// Names are as the files have them; descriptions are cleaned.
    skills: Vec<Skill>,
    /// The latest request.
    request: u64,
    /// Whether its reply brought jcode's list.
    complete: bool,
}

impl Cache {
    pub(super) fn has(&self, name: &str) -> bool {
        self.skills.iter().any(|skill| skill.name == name)
    }
}

impl Model {
    /// The listed skills of the current Session.
    pub(super) fn current_skills(&self) -> &[Skill] {
        let current = self.current().map(|session| session.id.as_str());
        if current == Some(self.skills.session_id.as_str()) {
            &self.skills.skills
        } else {
            &[]
        }
    }

    /// Skills offered after the commands. A command wins over a skill of the
    /// same name.
    pub(super) fn skill_suggestions<'a>(
        &'a self,
        typed: &'a str,
    ) -> impl Iterator<Item = Suggestion<'a>> {
        self.current_skills()
            .iter()
            .filter(move |skill| {
                skill.name.starts_with(typed)
                    && is_callable(&skill.name)
                    && !login::is_command(&skill.name)
            })
            .map(|skill| Suggestion {
                prefix: '/',
                word: &skill.name,
                arguments: "",
                description: &skill.description,
                scope: Some(skill.scope.as_str()),
            })
    }

    /// Whether `/name` goes out as a skill call, which looks for the skill
    /// again. A name the list does not have is an unknown command, unless the
    /// list may be out of date.
    pub(crate) fn may_be_skill(&self, name: &str) -> bool {
        let listed = self.current_skills().iter().any(|skill| skill.name == name);
        let complete = self.skills.complete
            && self
                .current()
                .is_some_and(|session| session.id == self.skills.session_id);
        is_callable(name) && !login::is_command(name) && (listed || !complete)
    }

    pub(super) fn typing_command(&self) -> bool {
        matches!(self.input.query(), Some((_, Query::Command(_))))
    }

    /// Ask for the list when a command is started, not at each key of it.
    pub(super) fn refresh_skills(&mut self, was_typing_command: bool) -> Option<Action> {
        if was_typing_command || !self.typing_command() {
            return None;
        }
        let session_id = self.current()?.id.clone();
        Some(self.list_skills(session_id, false))
    }

    pub(super) fn list_skills(&mut self, session_id: String, show: bool) -> Action {
        if self.skills.session_id != session_id {
            self.skills = Cache {
                session_id: session_id.clone(),
                request: self.skills.request,
                ..Cache::default()
            };
        }
        self.skills.request += 1;
        self.skills.complete = false;
        Action::ListSkills {
            session_id,
            request: self.skills.request,
            show,
        }
    }

    pub(super) fn receive_skills(&mut self, payload: &Value) {
        let (Some(session_id), Ok(mut skills)) = (
            payload["sessionId"].as_str(),
            Vec::<Skill>::deserialize(&payload["skills"]),
        ) else {
            return;
        };
        for skill in &mut skills {
            skill.description = clean(&skill.description);
        }
        let problem = payload["problem"].as_str().map(clean);
        if payload["show"] == true {
            self.show_skills(session_id, &skills, problem.as_deref());
        }
        if self.skills.session_id == session_id
            && payload["request"].as_u64() == Some(self.skills.request)
        {
            self.skills.complete = problem.is_none();
            self.skills.skills = skills;
            self.revision += 1;
        }
    }

    /// The `/skills` card: every skill, with why one cannot be called.
    fn show_skills(&mut self, session_id: &str, skills: &[Skill], problem: Option<&str>) {
        let Some(native_ref) = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| session.native_ref.clone())
        else {
            return;
        };
        let mut card = if skills.is_empty() {
            "No skills found".to_string()
        } else {
            "Skills".to_string()
        };
        for skill in skills {
            let shown: String = clean(&skill.name).chars().take(64).collect();
            let dir = clean(&skill.dir().display().to_string());
            let _ = write!(card, "\n{shown}  [{}]  {dir}", skill.scope.as_str());
            if !is_callable(&skill.name) {
                card.push_str("\n  hidden: not a callable name (A-Z a-z 0-9 _ -, at most 64)");
            } else if login::is_command(&skill.name) {
                let _ = write!(card, "\n  hidden: the command /{shown} has this name");
            }
        }
        if let Some(problem) = problem {
            let _ = write!(card, "\njcode's skills could not be read now: {problem}");
        }
        self.push(&native_ref, EntryKind::Card, &card);
        self.scroll = None;
    }
}
