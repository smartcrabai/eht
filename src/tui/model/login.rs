//! `/login`, `/logout` and `/auth` in the terminal UI (ADR-0026,
//! `tests/formal/tui_login.qnt`): what the screen shows and which keys do what.
//! The rules are those of [`crate::auth`]; the blocking calls run on workers.
//!
//! A key, code or pasted URL lives only in [`Panel::input`]. It never reaches
//! the composer, the transcript or a message.

use jcode_sdk::{LoginMethod, LoginProvider};
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use super::{Action, COMMANDS, EntryKind, Focus, Model};
use crate::auth::{self, Edit, Secret, Wait};
use crate::jcode::ProviderStatus;
use crate::models::Choice;
use crate::tui::choices::{ChoiceList, ListKind};

/// How this surface names its commands in messages.
pub(crate) const STATUS_COMMAND: &str = "`/auth`";
const LOGIN_COMMAND: &str = "`/login`";

const CANCELLED: &str = "Cancelled; nothing changed";

/// Something a worker must ask jcode for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthAction {
    /// Read the authentication status, for the list or the confirmation `id`.
    Statuses {
        id: u64,
    },
    /// Which Provider `/logout <input>` means, for a name only jcode knows.
    ResolveLogout {
        id: u64,
        input: Secret,
    },
    /// Run a browser or device login.
    Start {
        id: u64,
        provider: LoginProvider,
    },
    SaveKey {
        id: u64,
        provider: LoginProvider,
        key: Secret,
    },
    /// The pasted code or URL of the running login.
    Submit {
        id: u64,
        value: Secret,
    },
    Cancel {
        id: u64,
    },
    Logout {
        id: u64,
        provider: String,
    },
    /// `/auth`.
    Status,
}

/// A line for the chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Message {
    Info(String),
    Notice(String),
    Failure(String),
}

/// What a worker reports.
#[derive(Debug)]
pub(crate) enum AuthEvent {
    Statuses {
        id: u64,
        statuses: Result<Vec<ProviderStatus>, String>,
    },
    LogoutTarget {
        id: u64,
        target: Result<String, String>,
    },
    Url {
        id: u64,
        url: String,
        code: Option<String>,
    },
    Waiting {
        id: u64,
        wait: Wait,
    },
    SigningIn {
        id: u64,
    },
    /// Something to know while the login goes on.
    Note {
        id: u64,
        text: String,
    },
    /// The worker of `id` is done.
    Finished {
        id: u64,
        messages: Vec<Message>,
    },
    Report(Vec<Message>),
}

/// Where the login or logout of the open panel is.
#[derive(Debug)]
pub(crate) enum Stage {
    /// Reading the authentication status.
    Checking,
    ConfirmReplace,
    ConfirmLogout(String),
    /// jcode is preparing the sign-in URL.
    Starting,
    /// Browser or device login: the URL is on show.
    Waiting {
        url: String,
        code: Option<String>,
        /// `None` until the worker says what it waits for.
        wait: Option<Wait>,
    },
    /// Hidden API key entry.
    Key,
    /// An exchange or a key save is under way; it may already have stored
    /// the credential.
    SigningIn {
        url: Option<String>,
    },
    /// The login ended while something was being typed: the panel stays, so
    /// that the rest of it does not land in the composer. Holds the outcome.
    Ended(String),
}

#[derive(Debug)]
pub(crate) struct Panel {
    pub id: u64,
    /// The Provider being logged in to; `None` for a logout.
    pub provider: Option<LoginProvider>,
    pub stage: Stage,
    /// The hidden input. Never drawn.
    pub input: Secret,
    /// The last thing the flow said.
    pub note: Option<String>,
    pub scroll: u16,
}

impl Panel {
    fn new(id: u64, provider: Option<LoginProvider>, stage: Stage) -> Self {
        Self {
            id,
            provider,
            stage,
            input: Secret::default(),
            note: None,
            scroll: 0,
        }
    }

    pub(crate) fn url(&self) -> Option<&str> {
        match &self.stage {
            Stage::Waiting { url, .. } => Some(url),
            Stage::SigningIn { url } => url.as_deref(),
            _ => None,
        }
    }

    /// Whether what is typed now goes into the hidden input.
    pub(crate) fn takes_input(&self) -> bool {
        matches!(
            self.stage,
            Stage::Key
                | Stage::Waiting {
                    wait: Some(Wait::Paste { .. }),
                    ..
                }
        )
    }

    /// Whether a worker runs this stage and reports how it ends.
    fn has_worker(&self) -> bool {
        match self.stage {
            Stage::Starting | Stage::Waiting { .. } => true,
            Stage::SigningIn { .. } => self
                .provider
                .is_some_and(|p| p.method != LoginMethod::ApiKey),
            _ => false,
        }
    }
}

/// Whether `line` may be kept in the composer's history. A key may follow a
/// mistyped command, so an unknown one is kept only without arguments, and an
/// auth command only when every argument is one it knows.
pub(super) fn may_remember(line: &str) -> bool {
    let Some(command) = line.trim().strip_prefix('/') else {
        return true;
    };
    let mut words = command.split_whitespace();
    let name = words.next().unwrap_or_default();
    let rest = words.collect::<Vec<_>>().join(" ");
    if name == "mcp" {
        let after = command.strip_prefix(name).unwrap_or_default();
        return crate::mcp::write::may_remember(after);
    }
    if !is_auth_command(name) {
        return rest.is_empty() || is_command(name);
    }
    let known = || auth::auth_client().resolve_provider(&rest).is_some();
    match name {
        "auth" => rest.is_empty() || rest == "status",
        _ => rest.is_empty() || known(),
    }
}

/// Whether `name` is a command the composer knows.
pub(super) fn is_command(name: &str) -> bool {
    name == "q" || COMMANDS.iter().any(|(command, ..)| *command == name)
}

pub(super) fn is_auth_command(name: &str) -> bool {
    matches!(name, "login" | "logout" | "auth")
}

impl Model {
    /// Whether a login list or panel is open; Esc and Ctrl+C then cancel it.
    pub(crate) fn login_open(&self) -> bool {
        self.login.is_some()
            || self
                .choices
                .as_ref()
                .is_some_and(|list| list.kind.is_auth())
    }

    #[cfg(test)]
    pub(crate) fn auth_idle(&self) -> bool {
        self.auth_running.is_none()
    }

    fn next_auth_id(&mut self) -> u64 {
        self.last_request += 1;
        self.last_request
    }

    /// One login or logout at a time.
    fn auth_busy(&mut self) -> bool {
        let busy = self.login_open() || self.auth_running.is_some();
        if busy {
            self.notice = Some("A login or logout is still in progress".to_string());
        }
        busy
    }

    /// The `/login`, `/logout` and `/auth` commands.
    pub(super) fn auth_command(&mut self, name: &str, rest: &[&str]) -> Option<Action> {
        let input = rest.join(" ");
        match name {
            "auth" if rest.is_empty() || rest == ["status"] => {
                Some(Action::Auth(AuthAction::Status))
            }
            "login" | "logout" if self.auth_busy() => None,
            "login" if rest.is_empty() => self.open_provider_list(ListKind::Login),
            "logout" if rest.is_empty() => self.open_provider_list(ListKind::Logout),
            "login" => match auth::resolve_login(&auth::auth_client(), &input, LOGIN_COMMAND) {
                Ok(provider) => Some(self.begin_login(provider)),
                Err(error) => {
                    self.notice = Some(format!("{error:#}"));
                    None
                }
            },
            "logout" => self.begin_logout(&input),
            // Not echoed: what follows may be a key.
            _ => {
                self.notice = Some(
                    "Usage: /login [provider] · /logout [provider] · /auth · /help".to_string(),
                );
                None
            }
        }
    }

    fn open_provider_list(&mut self, kind: ListKind) -> Option<Action> {
        if self.choices.is_some() {
            self.notice = Some("A list is already open: Tab to it, Esc closes it".to_string());
            return None;
        }
        let id = self.next_auth_id();
        let mut list = ChoiceList::new(kind, None);
        list.loading = Some(id);
        self.choices = Some(list);
        self.focus = Focus::Choices;
        self.revision += 1;
        Some(Action::Auth(AuthAction::Statuses { id }))
    }

    /// Read the status first: whether to ask before replacing depends on it.
    fn begin_login(&mut self, provider: LoginProvider) -> Action {
        let id = self.next_auth_id();
        self.open_panel(Panel::new(id, Some(provider), Stage::Checking));
        Action::Auth(AuthAction::Statuses { id })
    }

    fn begin_logout(&mut self, input: &str) -> Option<Action> {
        let id = self.next_auth_id();
        let client = auth::auth_client();
        if client.resolve_provider(input).is_none() {
            self.open_panel(Panel::new(id, None, Stage::Checking));
            return Some(Action::Auth(AuthAction::ResolveLogout {
                id,
                input: Secret(input.to_string()),
            }));
        }
        let unread = || Ok(Vec::new());
        match auth::logout_target(&client, input, unread, STATUS_COMMAND) {
            Ok(target) => {
                self.open_panel(Panel::new(id, None, Stage::ConfirmLogout(target)));
            }
            Err(error) => self.notice = Some(format!("{error:#}")),
        }
        None
    }

    fn open_panel(&mut self, panel: Panel) {
        self.login = Some(panel);
        self.focus = Focus::Login;
        self.revision += 1;
    }

    fn close_panel(&mut self) {
        self.login = None;
        if self.focus == Focus::Login {
            self.focus = if self.questions.is_empty() {
                Focus::Input
            } else {
                Focus::Question
            };
        }
        self.revision += 1;
    }

    /// A row of the `/login` or `/logout` list was chosen.
    pub(super) fn choose_provider(&mut self, kind: ListKind, value: &str) -> Option<Action> {
        self.close_list();
        self.notice = None;
        if kind == ListKind::Logout {
            let id = self.next_auth_id();
            let stage = Stage::ConfirmLogout(value.to_string());
            self.open_panel(Panel::new(id, None, stage));
            return None;
        }
        let provider = auth::login_providers(&auth::auth_client())
            .into_iter()
            .find(|provider| provider.id == value)?;
        Some(self.begin_login(provider))
    }

    /// Esc or Ctrl+C on an open login: never touches the running turn.
    pub(super) fn cancel_login(&mut self) -> Option<Action> {
        let Some(panel) = &self.login else {
            self.close_list();
            self.say(Message::Notice(CANCELLED.to_string()));
            return None;
        };
        let id = panel.id;
        if panel.has_worker() {
            // The worker knows whether anything was stored, and says so.
            self.close_panel();
            return Some(Action::Auth(AuthAction::Cancel { id }));
        }
        let message = match panel.stage {
            Stage::Ended(_) => None,
            // A key save cannot be stopped.
            Stage::SigningIn { .. } => Some(format!(
                "Cancelled. The sign-in may already have been saved; check {STATUS_COMMAND}"
            )),
            _ => Some(CANCELLED.to_string()),
        };
        self.close_panel();
        if let Some(message) = message {
            self.say(Message::Notice(message));
        }
        None
    }

    /// Add `message` to the chat.
    fn say(&mut self, message: Message) {
        let (kind, text) = match message {
            Message::Info(text) => (EntryKind::Card, text),
            Message::Notice(text) => (EntryKind::Notice, text),
            Message::Failure(text) => (EntryKind::Failure, text),
        };
        // Without a Session the transcript shown is the one of the empty ref.
        let native_ref = self
            .current()
            .map(|session| session.native_ref.clone())
            .unwrap_or_default();
        self.push(&native_ref, kind, &text);
        self.scroll = None;
    }

    /// Keys of the focused panel.
    pub(super) fn on_login_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('d')) {
            return self.cancel_login();
        }
        let panel = self.login.as_mut()?;
        self.revision += 1;
        if ctrl && key.code == KeyCode::Char('y') {
            if let Some(url) = panel.url() {
                self.clipboard = Some(url.to_string());
                self.clipboard_label = Some("the sign-in URL");
            }
            return None;
        }
        match key.code {
            KeyCode::Up => panel.scroll = panel.scroll.saturating_sub(1),
            KeyCode::Down => panel.scroll = panel.scroll.saturating_add(1),
            _ => match &panel.stage {
                Stage::ConfirmReplace | Stage::ConfirmLogout(_) => return self.on_confirm_key(key),
                Stage::Ended(_) if key.code == KeyCode::Enter => return self.cancel_login(),
                _ if panel.takes_input() => {
                    if matches!(
                        auth::edit_hidden(&mut panel.input.0, &Event::Key(key)),
                        Edit::Submit
                    ) {
                        return self.submit_hidden();
                    }
                }
                _ => {}
            },
        }
        None
    }

    /// `[y/N]`: Enter keeps what is stored.
    fn on_confirm_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Char('y' | 'Y') if !key.modifiers.contains(KeyModifiers::CONTROL) => {}
            KeyCode::Char('n' | 'N') | KeyCode::Enter => return self.cancel_login(),
            _ => return None,
        }
        let panel = self.login.as_ref()?;
        if let Stage::ConfirmLogout(provider) = &panel.stage {
            let (id, provider) = (panel.id, provider.clone());
            self.close_panel();
            self.auth_running = Some(id);
            self.notice = Some(format!("Logging out of {provider}…"));
            return Some(Action::Auth(AuthAction::Logout { id, provider }));
        }
        self.continue_login()
    }

    /// Nothing is in the way of replacing: start the flow of the Provider.
    fn continue_login(&mut self) -> Option<Action> {
        let panel = self.login.as_mut()?;
        let (id, provider) = (panel.id, panel.provider?);
        self.revision += 1;
        if provider.method == LoginMethod::ApiKey {
            panel.stage = Stage::Key;
            return None;
        }
        panel.stage = Stage::Starting;
        self.auth_running = Some(id);
        Some(Action::Auth(AuthAction::Start { id, provider }))
    }

    fn submit_hidden(&mut self) -> Option<Action> {
        let panel = self.login.as_mut()?;
        if panel.input.0.is_empty() {
            return None;
        }
        let value = std::mem::take(&mut panel.input);
        let (id, provider) = (panel.id, panel.provider?);
        if matches!(panel.stage, Stage::Key) {
            panel.stage = Stage::SigningIn { url: None };
            self.auth_running = Some(id);
            return Some(Action::Auth(AuthAction::SaveKey {
                id,
                provider,
                key: value,
            }));
        }
        let url = panel.url().map(str::to_string);
        panel.stage = Stage::SigningIn { url };
        Some(Action::Auth(AuthAction::Submit { id, value }))
    }

    /// A paste while the panel is open goes into the hidden input or nowhere.
    pub(super) fn paste_into_panel(&mut self, text: &str) {
        if let Some(panel) = self.login.as_mut()
            && panel.takes_input()
        {
            auth::edit_hidden(&mut panel.input.0, &Event::Paste(text.to_string()));
            self.revision += 1;
        }
    }

    /// Fold what a worker reports; returns what it leads to.
    pub(crate) fn on_auth(&mut self, event: AuthEvent) -> Option<Action> {
        match event {
            AuthEvent::Statuses { id, statuses } => return self.receive_statuses(id, statuses),
            AuthEvent::LogoutTarget { id, target } => {
                let panel = self.login.as_mut().filter(|panel| panel.id == id)?;
                match target {
                    Ok(provider) => {
                        panel.stage = Stage::ConfirmLogout(provider);
                        self.revision += 1;
                    }
                    Err(error) => {
                        self.close_panel();
                        self.say(Message::Failure(error));
                    }
                }
            }
            AuthEvent::Url { id, url, code } => {
                let panel = self.login.as_mut().filter(|panel| panel.id == id)?;
                panel.stage = Stage::Waiting {
                    url,
                    code,
                    wait: None,
                };
                self.revision += 1;
            }
            AuthEvent::Waiting { id, wait: now } => {
                let panel = self.login.as_mut().filter(|panel| panel.id == id)?;
                if let Stage::Waiting { wait, .. } = &mut panel.stage {
                    *wait = Some(now);
                    self.revision += 1;
                }
            }
            AuthEvent::SigningIn { id } => {
                let panel = self.login.as_mut().filter(|panel| panel.id == id)?;
                let url = panel.url().map(str::to_string);
                panel.stage = Stage::SigningIn { url };
                self.revision += 1;
            }
            AuthEvent::Note { id, text } => {
                let panel = self.login.as_mut().filter(|panel| panel.id == id)?;
                panel.note = Some(text.clone());
                self.say(Message::Notice(text));
            }
            AuthEvent::Finished { id, messages } => self.finish_auth(id, messages),
            AuthEvent::Report(messages) => {
                for message in messages {
                    self.say(message);
                }
            }
        }
        None
    }

    fn finish_auth(&mut self, id: u64, messages: Vec<Message>) {
        if self.auth_running == Some(id) {
            self.auth_running = None;
            self.notice = None;
            self.revision += 1;
        }
        if let Some(panel) = self.login.as_mut().filter(|panel| panel.id == id) {
            if panel.input.0.is_empty() {
                self.close_panel();
            } else {
                let (Message::Info(text) | Message::Notice(text) | Message::Failure(text)) =
                    messages
                        .first()
                        .cloned()
                        .unwrap_or_else(|| Message::Info("The login is over".to_string()));
                panel.stage = Stage::Ended(text);
                panel.input = Secret::default();
                self.revision += 1;
            }
        }
        for message in messages {
            self.say(message);
        }
    }

    fn receive_statuses(
        &mut self,
        id: u64,
        statuses: Result<Vec<ProviderStatus>, String>,
    ) -> Option<Action> {
        if let Some(panel) = self.login.as_ref().filter(|panel| panel.id == id) {
            let provider = panel.provider?;
            if !matches!(panel.stage, Stage::Checking) {
                return None;
            }
            if !auth::may_be_logged_in(statuses.as_deref().ok(), provider.id) {
                return self.continue_login();
            }
            self.login.as_mut()?.stage = Stage::ConfirmReplace;
            self.revision += 1;
            return None;
        }
        let list = self
            .choices
            .as_mut()
            .filter(|list| list.loading == Some(id))?;
        let items = if list.kind == ListKind::Login {
            login_choices(statuses.as_deref().unwrap_or_default())
        } else {
            match statuses {
                Ok(statuses) => logout_choices(&statuses),
                Err(error) => {
                    self.close_list();
                    self.say(Message::Failure(error));
                    return None;
                }
            }
        };
        if items.is_empty() {
            self.close_list();
            self.say(Message::Info(
                "Not logged in to any provider that can be logged out".to_string(),
            ));
            return None;
        }
        list.fill_unmarked(items);
        self.revision += 1;
        None
    }
}

/// The Providers of `eht login`, marked where a credential exists.
fn login_choices(statuses: &[ProviderStatus]) -> Vec<Choice> {
    auth::login_providers(&auth::auth_client())
        .into_iter()
        .map(|provider| Choice {
            value: provider.id.to_string(),
            name: provider.display_name.to_string(),
            provider: provider.detail.to_string(),
            current: statuses
                .iter()
                .any(|s| s.id == provider.id && auth::is_configured(s)),
        })
        .collect()
}

fn logout_choices(statuses: &[ProviderStatus]) -> Vec<Choice> {
    statuses
        .iter()
        .filter(|s| auth::is_configured(s) && auth::can_log_out(&s.id))
        .map(|s| Choice {
            value: s.id.clone(),
            name: s.display_name.clone(),
            provider: s.id.clone(),
            current: true,
        })
        .collect()
}
