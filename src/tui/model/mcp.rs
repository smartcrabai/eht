//! `/mcp` in the terminal UI: the server list, the actions of one server and
//! their results. The config changes only when the user types or picks it
//! ([`crate::mcp::write`]).

use serde::Deserialize;
use serde_json::Value;

use super::{Action, EntryKind, Focus, Model, Query, Suggestion};
use crate::mcp::write::{self, Change, NewServer};
use crate::mcp::{Overview, SUBCOMMANDS, Scope, Server};
use crate::models::Choice;
use crate::tui::choices::{ChoiceList, ListKind};

const USAGE: &str = "Usage: /mcp [list | test <name> | login <name> | logout <name> | add [<name> …] \
    | remove|enable|disable <name> [--scope user|project]]";

/// Something a worker must do for `/mcp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpAction {
    /// The rows and their status, for the list or for `/mcp list` (`print`).
    Overview {
        session_id: Option<String>,
        workspace: String,
        request: u64,
        print: bool,
    },
    /// The names completion offers.
    Names { workspace: String },
    Test {
        session_id: Option<String>,
        workspace: String,
        name: String,
    },
    Logout {
        session_id: Option<String>,
        workspace: String,
        name: String,
    },
    /// Takes over the terminal until jcode is done.
    Login { workspace: String, name: String },
    Add {
        session_id: Option<String>,
        workspace: String,
        server: NewServer,
    },
    /// Remove, enable or disable.
    Change {
        session_id: Option<String>,
        workspace: String,
        name: String,
        scope: Scope,
        change: Change,
    },
}

impl McpAction {
    /// What the status line says until the reply is there.
    pub(super) fn progress(&self) -> Option<String> {
        match self {
            Self::Overview { print: true, .. } => Some("Reading the MCP servers…".to_string()),
            Self::Test { name, .. } => Some(format!("Testing {name}…")),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct State {
    /// The rows of the open list.
    overview: Overview,
    /// The scope of the entry whose actions are open.
    subject_scope: Option<Scope>,
    /// Names to complete and whether each is a remote server.
    names: Vec<(String, bool)>,
    names_workspace: String,
}

impl Model {
    pub(super) fn mcp_workspace(&self) -> String {
        self.current().map_or_else(
            || self.workspace.clone(),
            |session| session.workspace.path.to_string_lossy().into_owned(),
        )
    }

    pub(super) fn mcp_command(&mut self, rest: &[&str]) -> Option<Action> {
        let workspace = self.mcp_workspace();
        let session_id = self.current().map(|session| session.id.clone());
        let action = match rest {
            [] => return self.open_mcp_list(workspace, session_id),
            ["list"] => {
                self.last_request += 1;
                McpAction::Overview {
                    session_id,
                    workspace,
                    request: self.last_request,
                    print: true,
                }
            }
            [subcommand @ ("test" | "login" | "logout"), name @ ..] if !name.is_empty() => {
                return Some(self.mcp_run(subcommand, name.join(" ")));
            }
            [subcommand @ ("remove" | "enable" | "disable"), words @ ..] => {
                return self.mcp_typed_change(subcommand, words);
            }
            _ => {
                self.notice = Some(USAGE.to_string());
                return None;
            }
        };
        Some(Action::Mcp(action))
    }

    /// What follows `/mcp add`, as typed; nothing opens the steps. A refusal
    /// names no value.
    pub(super) fn mcp_add(&mut self, arguments: &str) -> Option<Action> {
        if arguments.trim().is_empty() {
            self.open_mcp_add();
            return None;
        }
        match write::parse_add(arguments) {
            Ok(server) => Some(Action::Mcp(McpAction::Add {
                session_id: self.current().map(|session| session.id.clone()),
                workspace: self.mcp_workspace(),
                server,
            })),
            Err(refusal) => {
                self.notice = Some(refusal);
                None
            }
        }
    }

    /// `<name> [--scope user|project]` of `remove`, `enable` or `disable`.
    fn mcp_typed_change(&mut self, subcommand: &str, words: &[&str]) -> Option<Action> {
        let mut words = words.to_vec();
        let mut scope = Some(Scope::User);
        if let Some(at) = words.iter().position(|word| *word == "--scope") {
            let end = words.len().min(at + 2);
            let value = words.drain(at..end).nth(1);
            scope = value.and_then(write::parse_scope);
        }
        let Some(scope) = scope.filter(|_| !words.is_empty()) else {
            self.notice = Some(USAGE.to_string());
            return None;
        };
        Some(self.mcp_change(subcommand, words.join(" "), scope))
    }

    fn mcp_change(&mut self, subcommand: &str, name: String, scope: Scope) -> Action {
        Action::Mcp(McpAction::Change {
            session_id: self.current().map(|session| session.id.clone()),
            workspace: self.mcp_workspace(),
            name,
            scope,
            change: match subcommand {
                "enable" => Change::Enable,
                "disable" => Change::Disable,
                _ => Change::Remove,
            },
        })
    }

    /// `test`, `login` or `logout` of one server.
    fn mcp_run(&mut self, subcommand: &str, name: String) -> Action {
        let workspace = self.mcp_workspace();
        let session_id = self.current().map(|session| session.id.clone());
        Action::Mcp(match subcommand {
            "login" => McpAction::Login { workspace, name },
            "logout" => McpAction::Logout {
                session_id,
                workspace,
                name,
            },
            _ => McpAction::Test {
                session_id,
                workspace,
                name,
            },
        })
    }

    fn open_mcp_list(&mut self, workspace: String, session_id: Option<String>) -> Option<Action> {
        if self.choices.is_some() {
            self.notice = Some("A list is already open: Tab to it, Esc closes it".to_string());
            return None;
        }
        self.last_request += 1;
        let mut list = ChoiceList::new(ListKind::Mcp, session_id.clone());
        list.loading = Some(self.last_request);
        self.choices = Some(list);
        self.focus = Focus::Choices;
        self.revision += 1;
        Some(Action::Mcp(McpAction::Overview {
            session_id,
            workspace,
            request: self.last_request,
            print: false,
        }))
    }

    /// The row behind a line of the `/mcp` list.
    pub(crate) fn mcp_row(&self, choice: &Choice) -> Option<&Server> {
        self.mcp
            .overview
            .servers
            .get(choice.value.parse::<usize>().ok()?)
    }

    pub(crate) fn mcp_note(&self) -> Option<&str> {
        self.mcp.overview.note.as_deref()
    }

    pub(crate) fn mcp_broken(&self) -> &[String] {
        &self.mcp.overview.broken
    }

    /// Enter on a server: its actions, unless jcode does not use this entry.
    pub(super) fn choose_mcp_server(&mut self, value: &str) -> Option<Action> {
        let server = self.mcp_row(&Choice {
            value: value.to_string(),
            ..Choice::default()
        })?;
        if server.status == crate::mcp::Status::Overridden {
            self.notice = Some(format!(
                "This entry of {} is overridden: actions are on the winning one",
                server.name
            ));
            self.revision += 1;
            return None;
        }
        let mut actions = vec![("test", "connect once and list its tools".to_string())];
        if server.remote() {
            actions.push(("login", "sign in with OAuth, in this terminal".to_string()));
            actions.push(("logout", "forget the stored login".to_string()));
        }
        // Claude Code's entries are read-only.
        let scope = server.scope.filter(|scope| *scope != Scope::Claude);
        if let Some(scope) = scope {
            // A project change needs the folder approved again (ADR-0029).
            let (file, applies) = if scope == Scope::Project {
                (".mcp.json", "after eht is run again")
            } else {
                ("jcode's mcp.json", "from the next /new")
            };
            let toggle = if server.enabled { "disable" } else { "enable" };
            actions.push((toggle, format!("in {file}, {applies}")));
            actions.push(("remove", format!("from {file}")));
        }
        let name = server.name.clone();
        let session_id = self.choices.as_ref()?.session_id.clone();
        let mut list = ChoiceList::new(ListKind::McpActions, session_id);
        list.subject = name;
        list.fill(
            actions
                .into_iter()
                .map(|(word, description)| Choice {
                    value: word.to_string(),
                    name: word.to_string(),
                    provider: description,
                    current: false,
                })
                .collect(),
        );
        self.choices = Some(list);
        self.mcp.subject_scope = scope;
        self.notice = None;
        self.revision += 1;
        None
    }

    pub(super) fn choose_mcp_action(&mut self, action: &str) -> Option<Action> {
        let name = self.choices.as_ref()?.subject.clone();
        self.close_list();
        let action = match (action, self.mcp.subject_scope) {
            ("remove" | "enable" | "disable", Some(scope)) => self.mcp_change(action, name, scope),
            _ => self.mcp_run(action, name),
        };
        self.show_progress(Some(&action));
        Some(action)
    }

    /// Say what is under way, after any diagnostic of the command.
    pub(super) fn show_progress(&mut self, action: Option<&Action>) {
        self.notice = match action {
            Some(Action::Mcp(action)) => action.progress(),
            _ => None,
        };
    }

    /// Completion starts on a server name: read the names once.
    pub(super) fn refresh_mcp_names(&mut self, was_naming: bool) -> Option<Action> {
        if was_naming || !self.naming_mcp_server() {
            return None;
        }
        let workspace = self.mcp_workspace();
        Some(Action::Mcp(McpAction::Names { workspace }))
    }

    pub(super) fn naming_mcp_server(&self) -> bool {
        matches!(self.input.query(), Some((_, Query::McpServer { .. })))
    }

    pub(super) fn mcp_subcommands(typed: &str) -> Vec<Suggestion<'static>> {
        let mut offered: Vec<_> = SUBCOMMANDS
            .iter()
            .filter(|(word, ..)| word.starts_with(typed))
            .map(|&(word, arguments, description)| Suggestion {
                prefix: "",
                word,
                arguments,
                description,
                scope: None,
            })
            .collect();
        if let Some(exact) = offered.iter().position(|offer| offer.word == typed) {
            offered[..=exact].rotate_right(1);
        }
        offered
    }

    /// Server names for `action`; only remote servers have a login.
    pub(super) fn mcp_servers<'a>(&'a self, action: &str, typed: &str) -> Vec<Suggestion<'a>> {
        if self.mcp.names_workspace != self.mcp_workspace() {
            return Vec::new();
        }
        let mut offered: Vec<_> = self
            .mcp
            .names
            .iter()
            .filter(|(name, remote)| {
                name.starts_with(typed)
                    && match action {
                        "login" | "logout" => *remote,
                        "test" => true,
                        // A completed name is parsed again with what follows.
                        _ => !name.starts_with('-') && !name.contains(char::is_whitespace),
                    }
            })
            .map(|(name, _)| Suggestion {
                prefix: "",
                word: name,
                arguments: "",
                description: "",
                scope: None,
            })
            .collect();
        if let Some(exact) = offered.iter().position(|offer| offer.word == typed) {
            offered[..=exact].rotate_right(1);
        }
        offered
    }

    fn keep_mcp_names(&mut self, workspace: &str, overview: &Overview) {
        self.mcp.names_workspace = workspace.to_string();
        self.mcp.names = overview
            .names()
            .into_iter()
            .map(|name| {
                let remote = overview
                    .servers
                    .iter()
                    .find(|server| server.name == name)
                    .is_some_and(Server::remote);
                (name, remote)
            })
            .collect();
        self.revision += 1;
    }

    pub(super) fn receive_mcp(&mut self, payload: &Value) {
        let workspace = payload["workspace"].as_str().unwrap_or_default();
        let overview = Overview::deserialize(&payload["overview"]);
        if let Ok(overview) = &overview {
            self.keep_mcp_names(workspace, overview);
        }
        // Names only, for completion.
        let Some(request) = payload["request"].as_u64() else {
            return;
        };
        let error = payload["error"].as_str().unwrap_or("no reply");
        if payload["print"] == true {
            self.notice = None;
            match overview {
                Ok(overview) => self.mcp_card(payload["sessionId"].as_str(), &overview.table()),
                Err(_) => self.command_diagnostic(format!("could not list MCP servers: {error}")),
            }
            return;
        }
        let waiting = self
            .choices
            .as_mut()
            .filter(|list| list.loading == Some(request));
        let Some(list) = waiting else {
            return;
        };
        if let Ok(overview) = overview {
            list.fill_unmarked(
                overview
                    .servers
                    .iter()
                    .enumerate()
                    .map(|(index, server)| Choice {
                        value: index.to_string(),
                        name: server.name.clone(),
                        // What the filter matches beside the name.
                        provider: server.cells().join(" "),
                        current: false,
                    })
                    .collect(),
            );
            self.mcp.overview = overview;
            self.revision += 1;
        } else {
            self.close_list();
            self.command_diagnostic(format!("could not list MCP servers: {error}"));
        }
    }

    /// The output of `test` or `logout`.
    pub(super) fn receive_mcp_output(&mut self, payload: &Value) {
        let Some(text) = payload["text"].as_str() else {
            return;
        };
        self.notice = None;
        self.mcp_card(payload["sessionId"].as_str(), text);
    }

    /// Into the transcript of the Session that asked.
    fn mcp_card(&mut self, session_id: Option<&str>, text: &str) {
        let native_ref = self
            .sessions
            .iter()
            .find(|session| Some(session.id.as_str()) == session_id)
            .map(|session| session.native_ref.clone())
            .unwrap_or_default();
        self.push(&native_ref, EntryKind::Card, text);
        self.scroll = None;
    }
}

#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;
