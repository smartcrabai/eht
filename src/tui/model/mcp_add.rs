//! A bare `/mcp add`: the parts of a server, asked one step at a time. The
//! rules and the write are those of the typed command ([`crate::mcp::write`]).
//!
//! What is typed lives only in [`Wizard`]: it never reaches the composer, its
//! history, the transcript or a message.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{Action, EntryKind, Focus, McpAction, Model};
use crate::mcp::Scope;
use crate::mcp::write::{self, NewServer, Target};
use crate::tui::composer::Composer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Name,
    Transport,
    /// The command line or the URL.
    Target,
    /// Env (stdio) or headers (http), zero or more.
    Pairs,
    Scope,
    Confirm,
}

pub(crate) struct Wizard {
    pub step: Step,
    /// The field of the step on show.
    pub input: Composer,
    /// The highlighted option of a choice.
    pub cursor: usize,
    /// Why the last input was refused.
    pub error: Option<String>,
    pub scroll: u16,
    name: String,
    target: Target,
    scope: Scope,
    session_id: Option<String>,
    workspace: String,
}

/// Without the values.
impl std::fmt::Debug for Wizard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Wizard")
            .field("step", &self.step)
            .finish_non_exhaustive()
    }
}

impl Wizard {
    pub(crate) fn http(&self) -> bool {
        matches!(self.target, Target::Remote { .. })
    }

    pub(crate) fn heading(&self) -> &'static str {
        match self.step {
            Step::Name => "name (1/6)",
            Step::Transport => "type (2/6)",
            Step::Target if self.http() => "URL (3/6)",
            Step::Target => "command (3/6)",
            Step::Pairs if self.http() => "headers (4/6)",
            Step::Pairs => "environment (4/6)",
            Step::Scope => "scope (5/6)",
            Step::Confirm => "confirm (6/6)",
        }
    }

    pub(crate) fn options(&self) -> [&'static str; 2] {
        if self.step == Step::Transport {
            ["stdio: run a local command", "http: connect to a URL"]
        } else {
            [
                "user: jcode's mcp.json, for every folder",
                "project: .mcp.json in this folder",
            ]
        }
    }

    pub(crate) fn pair_names(&self) -> impl Iterator<Item = &str> {
        let (Target::Stdio { env: pairs, .. } | Target::Remote { headers: pairs, .. }) =
            &self.target;
        pairs.iter().map(|(name, _)| name.as_str())
    }

    /// What `y` writes.
    pub(crate) fn summary(&self) -> Vec<String> {
        let file = if self.scope == Scope::Project {
            format!(
                "{}/.mcp.json (project)",
                crate::trust::printable(&self.workspace)
            )
        } else {
            "jcode's mcp.json (user)".to_string()
        };
        let mut lines = vec![
            "Write this server? [y/N]".to_string(),
            format!("File: {file}"),
            format!("Name: {}", self.name),
        ];
        lines.extend(write::preview(&self.target).lines().map(str::to_string));
        if self.scope == Scope::Project {
            lines.push(
                "A project change asks for your approval again: eht must be run again.".to_string(),
            );
        }
        lines
    }

    fn goto(&mut self, step: Step) {
        self.step = step;
        self.input = Composer::default();
        self.error = None;
        self.cursor = 0;
    }

    /// Enter on a text step: take the field, or say why not.
    fn take_field(&mut self) -> Result<(), String> {
        let text = self.input.text().trim().to_string();
        match (self.step, &mut self.target) {
            (Step::Name, _) => {
                write::check_name(&text)?;
                self.name = text;
                self.goto(Step::Transport);
            }
            (Step::Target, Target::Stdio { command, args, .. }) => {
                (*command, *args) = write::parse_command(&text)?;
                self.goto(Step::Pairs);
            }
            (Step::Target, Target::Remote { url, .. }) => {
                write::check_url("The server", &text)?;
                *url = text;
                self.goto(Step::Pairs);
            }
            (Step::Pairs, _) if text.is_empty() => self.goto(Step::Scope),
            (Step::Pairs, target) => {
                let added = match target {
                    Target::Stdio { env, .. } => write::add_env(&text, env),
                    Target::Remote { headers, .. } => write::add_header(&text, headers),
                };
                // A refused entry may be a secret: it does not stay on screen.
                self.input = Composer::default();
                added?;
                self.error = None;
            }
            _ => {}
        }
        Ok(())
    }

    /// Enter on a choice.
    fn take_choice(&mut self) {
        if self.step == Step::Transport {
            self.target = if self.cursor == 1 {
                Target::Remote {
                    url: String::new(),
                    headers: Vec::new(),
                }
            } else {
                Target::Stdio {
                    command: String::new(),
                    args: Vec::new(),
                    env: Vec::new(),
                }
            };
            self.goto(Step::Target);
        } else {
            self.scope = if self.cursor == 1 {
                Scope::Project
            } else {
                Scope::User
            };
            self.goto(Step::Confirm);
        }
    }
}

impl Model {
    pub(super) fn open_mcp_add(&mut self) {
        if self.choices.is_some() {
            self.notice = Some("A list is already open: Tab to it, Esc closes it".to_string());
            return;
        }
        self.mcp_add = Some(Wizard {
            step: Step::Name,
            input: Composer::default(),
            cursor: 0,
            error: None,
            scroll: 0,
            name: String::new(),
            target: Target::Stdio {
                command: String::new(),
                args: Vec::new(),
                env: Vec::new(),
            },
            scope: Scope::User,
            session_id: self.current().map(|session| session.id.clone()),
            workspace: self.mcp_workspace(),
        });
        self.focus = Focus::McpAdd;
        self.revision += 1;
    }

    fn close_mcp_add(&mut self) -> Option<Wizard> {
        let wizard = self.mcp_add.take()?;
        if self.focus == Focus::McpAdd {
            self.focus = if self.questions.is_empty() {
                Focus::Input
            } else {
                Focus::Question
            };
        }
        self.revision += 1;
        Some(wizard)
    }

    /// Esc, Ctrl+C or "no": nothing is written.
    pub(super) fn cancel_mcp_add(&mut self) -> Option<Action> {
        self.close_mcp_add()?;
        let native_ref = self
            .current()
            .map(|session| session.native_ref.clone())
            .unwrap_or_default();
        self.push(&native_ref, EntryKind::Notice, "Cancelled; nothing changed");
        self.scroll = None;
        None
    }

    /// Keys of the focused steps.
    pub(super) fn on_mcp_add_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('d')) {
            return self.cancel_mcp_add();
        }
        let wizard = self.mcp_add.as_mut()?;
        self.revision += 1;
        let enter = key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT);
        match wizard.step {
            Step::Transport | Step::Scope => match key.code {
                KeyCode::Up | KeyCode::Char('1') => wizard.cursor = 0,
                KeyCode::Down | KeyCode::Char('2') => wizard.cursor = 1,
                _ if enter => wizard.take_choice(),
                _ => {}
            },
            Step::Confirm => match key.code {
                KeyCode::Up => wizard.scroll = wizard.scroll.saturating_sub(1),
                KeyCode::Down => wizard.scroll = wizard.scroll.saturating_add(1),
                KeyCode::Char('y' | 'Y') if !ctrl => return self.write_mcp_add(),
                KeyCode::Char('n' | 'N') => return self.cancel_mcp_add(),
                _ if enter => return self.cancel_mcp_add(),
                _ => {}
            },
            _ if enter => {
                if let Err(refusal) = wizard.take_field() {
                    wizard.error = Some(refusal);
                }
            }
            _ => {
                wizard.input.on_key(key);
            }
        }
        None
    }

    fn write_mcp_add(&mut self) -> Option<Action> {
        let wizard = self.close_mcp_add()?;
        let action = Action::Mcp(McpAction::Add {
            session_id: wizard.session_id,
            workspace: wizard.workspace,
            server: NewServer::new(wizard.name, wizard.scope, wizard.target),
        });
        self.show_progress(Some(&action));
        Some(action)
    }

    /// A paste goes into the field of a text step, or nowhere.
    pub(super) fn paste_into_mcp_add(&mut self, text: &str) {
        if let Some(wizard) = self.mcp_add.as_mut()
            && matches!(wizard.step, Step::Name | Step::Target | Step::Pairs)
        {
            // A copied line often ends in a newline, which is not part of it.
            wizard.input.insert(text.trim_end_matches(['\r', '\n']));
            self.revision += 1;
        }
    }
}

#[cfg(test)]
#[path = "mcp_add_tests.rs"]
mod tests;
