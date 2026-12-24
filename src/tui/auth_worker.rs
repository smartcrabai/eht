//! Workers behind `/login`, `/logout` and `/auth`: every jcode subprocess and
//! runtime call of [`crate::auth`] runs here, off the UI thread.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use jcode_sdk::{AuthFlow, AuthPrompt, JcodeClient, LoginProvider};

use super::model::AuthAction;
use super::model::login::{AuthEvent, Message, STATUS_COMMAND};
use crate::auth::{self, Input, LoginUi, Secret, Wait};
use crate::jcode;

/// How long quitting waits for a login to be cancelled and cleaned up.
const SHUTDOWN_BOUND: Duration = Duration::from_secs(6);

/// What the UI tells a running browser or device login.
enum Command {
    Submit(Secret),
    Cancel,
}

/// The part of a cancellation that reaches a login which cannot listen.
#[derive(Default)]
struct Token {
    cancelled: bool,
    /// Set while the flow asks jcode for its URL.
    starting: Option<AuthFlow>,
}

fn lock(token: &Mutex<Token>) -> MutexGuard<'_, Token> {
    token.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A worker that changes credentials, or may.
struct Worker {
    id: u64,
    thread: JoinHandle<()>,
    commands: Option<Sender<Command>>,
    token: Arc<Mutex<Token>>,
}

impl Worker {
    fn cancel(&self) {
        let mut token = lock(&self.token);
        token.cancelled = true;
        if let Some(flow) = token.starting.take() {
            // Cleaning up runs jcode again, so not on the UI thread.
            std::thread::spawn(move || flow.cancel());
        }
        if let Some(commands) = &self.commands {
            let _ = commands.send(Command::Cancel);
        }
    }
}

pub(crate) struct AuthWorkers {
    events: Sender<AuthEvent>,
    received: Receiver<AuthEvent>,
    workers: Vec<Worker>,
}

impl AuthWorkers {
    pub(crate) fn new() -> Self {
        let (events, received) = channel();
        Self {
            events,
            received,
            workers: Vec::new(),
        }
    }

    /// The next report, if one has arrived.
    pub(crate) fn try_recv(&mut self) -> Option<AuthEvent> {
        self.received.try_recv().ok()
    }

    #[cfg(test)]
    pub(crate) fn recv_timeout(&mut self, timeout: Duration) -> Option<AuthEvent> {
        self.received.recv_timeout(timeout).ok()
    }

    pub(crate) fn run(&mut self, action: AuthAction) {
        self.workers.retain(|worker| !worker.thread.is_finished());
        match action {
            AuthAction::Statuses { id } => self.report(move || AuthEvent::Statuses {
                id,
                statuses: jcode::auth_status().map_err(|error| format!("{error:#}")),
            }),
            AuthAction::ResolveLogout { id, input } => {
                self.report(move || AuthEvent::LogoutTarget {
                    id,
                    target: auth::logout_target(
                        &auth::auth_client(),
                        &input.0,
                        jcode::auth_status,
                        STATUS_COMMAND,
                    )
                    .map_err(|error| format!("{error:#}")),
                });
            }
            AuthAction::Status => self.report(|| AuthEvent::Report(status_messages())),
            AuthAction::Start { id, provider } => {
                let (commands, listen) = channel();
                let token = Arc::new(Mutex::new(Token::default()));
                let ui = TuiLogin {
                    id,
                    events: self.events.clone(),
                    commands: listen,
                    token: Arc::clone(&token),
                    shown: false,
                    exchanging: false,
                };
                self.change(id, Some(commands), token, move || log_in(provider, ui));
            }
            AuthAction::SaveKey { id, provider, key } => {
                self.change(id, None, Arc::default(), move || save_key(provider, &key));
            }
            AuthAction::Logout { id, provider } => {
                self.change(id, None, Arc::default(), move || log_out(&provider));
            }
            AuthAction::Submit { id, value } => {
                if let Some(commands) = self.worker(id).and_then(|w| w.commands.as_ref()) {
                    let _ = commands.send(Command::Submit(value));
                }
            }
            AuthAction::Cancel { id } => {
                if let Some(worker) = self.worker(id) {
                    worker.cancel();
                }
            }
        }
    }

    /// Quitting cancels a login, and waits a bounded time for its clean-up.
    pub(crate) fn shutdown(&mut self) {
        for worker in &self.workers {
            worker.cancel();
        }
        let deadline = Instant::now() + SHUTDOWN_BOUND;
        while self.workers.iter().any(|w| !w.thread.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn worker(&self, id: u64) -> Option<&Worker> {
        self.workers.iter().find(|worker| worker.id == id)
    }

    /// Run a read-only call and send what it finds.
    fn report(&self, work: impl FnOnce() -> AuthEvent + Send + 'static) {
        let events = self.events.clone();
        spawn(move || {
            let _ = events.send(work());
        });
    }

    /// Run a login, key save or logout; its end is always reported.
    fn change(
        &mut self,
        id: u64,
        commands: Option<Sender<Command>>,
        token: Arc<Mutex<Token>>,
        work: impl FnOnce() -> Vec<Message> + Send + 'static,
    ) {
        let events = self.events.clone();
        let thread = spawn(move || {
            let messages = work();
            let _ = events.send(AuthEvent::Finished { id, messages });
        });
        if let Some(thread) = thread {
            self.workers.push(Worker {
                id,
                thread,
                commands,
                token,
            });
        } else {
            let messages = vec![Message::Failure("could not start the login".to_string())];
            let _ = self.events.send(AuthEvent::Finished { id, messages });
        }
    }
}

fn spawn(work: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("eht-tui-auth".to_string())
        .spawn(work)
        .inspect_err(|error| tracing::error!(%error, "could not start a login thread"))
        .ok()
}

fn status_messages() -> Vec<Message> {
    vec![match jcode::auth_status() {
        Ok(providers) => Message::Info(auth::status_lines(&providers, "/login").join("\n")),
        Err(error) => Message::Failure(format!("{error:#}")),
    }]
}

/// Tell the runtime that a credential changed, so that open Sessions and the
/// next model list use it.
fn reload(client: Result<JcodeClient>, provider: &str) -> Option<Message> {
    let result = client.and_then(|client| Ok(client.notify_auth_changed(provider)?));
    result.err().map(|error| {
        Message::Notice(format!(
            "The jcode runtime could not be told about the new login: {error:#}"
        ))
    })
}

fn log_in(provider: LoginProvider, mut ui: TuiLogin) -> Vec<Message> {
    match auth::browser_login(&auth::auth_client(), &provider, &mut ui) {
        Ok(result) => {
            let mut lines = auth::logged_in_lines(&provider, result, STATUS_COMMAND).into_iter();
            let mut messages: Vec<_> = lines.next().map(Message::Info).into_iter().collect();
            messages.extend(lines.map(Message::Notice));
            messages.extend(reload(jcode::connect_shared_runtime(), provider.id));
            messages
        }
        Err(error) if lock(&ui.token).cancelled => {
            // Stopped before there was a URL: whatever jcode says, nothing
            // can have been stored.
            let text = if ui.shown {
                format!("Login {error:#}")
            } else {
                "Login cancelled; nothing changed".to_string()
            };
            let mut messages = vec![Message::Notice(text)];
            if ui.exchanging {
                messages.extend(reload(jcode::connect_shared_runtime(), provider.id));
            }
            messages
        }
        Err(error) => vec![Message::Failure(format!(
            "Login to {} failed: {error:#}",
            provider.display_name
        ))],
    }
}

fn save_key(provider: LoginProvider, key: &Secret) -> Vec<Message> {
    let saved = jcode::connect_shared_runtime().and_then(|client| {
        let text = auth::save_api_key(&client, &provider, &key.0)?;
        Ok((client, text))
    });
    match saved {
        Ok((client, text)) => {
            let mut messages = vec![Message::Info(text)];
            messages.extend(reload(Ok(client), provider.id));
            messages
        }
        Err(error) => vec![Message::Failure(format!("{error:#}"))],
    }
}

fn log_out(provider: &str) -> Vec<Message> {
    let mut messages = Vec::new();
    let result = auth::remove_credential(provider, &mut |line| messages.push(Message::Info(line)));
    if let Err(error) = result {
        messages.push(Message::Failure(format!("{error:#}")));
    }
    messages
}

/// A browser or device login shown in the panel.
struct TuiLogin {
    id: u64,
    events: Sender<AuthEvent>,
    commands: Receiver<Command>,
    token: Arc<Mutex<Token>>,
    /// The URL has been shown.
    shown: bool,
    /// A token exchange may have stored the credential.
    exchanging: bool,
}

impl TuiLogin {
    fn send(&self, event: AuthEvent) {
        // A closed channel means the UI is gone; quitting cancels the flow.
        let _ = self.events.send(event);
    }

    fn exchange(&mut self) {
        self.exchanging = true;
        self.send(AuthEvent::SigningIn { id: self.id });
    }
}

impl LoginUi for TuiLogin {
    fn status_command(&self) -> &'static str {
        STATUS_COMMAND
    }

    fn started(&mut self, flow: &AuthFlow) -> Result<()> {
        let mut token = lock(&self.token);
        if token.cancelled {
            bail!("cancelled; nothing changed");
        }
        token.starting = Some(flow.clone());
        Ok(())
    }

    fn show(&mut self, prompt: &AuthPrompt) -> Result<()> {
        {
            let mut token = lock(&self.token);
            token.starting = None;
            if token.cancelled {
                // Before the browser opens for a login nobody wants.
                bail!("cancelled; nothing changed");
            }
        }
        self.shown = true;
        self.send(AuthEvent::Url {
            id: self.id,
            url: prompt.auth_url.clone(),
            code: prompt.user_code.clone(),
        });
        Ok(())
    }

    fn waiting(&mut self, wait: Wait) -> Result<()> {
        // The device flow asks for the token from here on.
        self.exchanging |= wait == Wait::Device;
        self.send(AuthEvent::Waiting { id: self.id, wait });
        Ok(())
    }

    fn redirected(&mut self) {
        self.exchange();
    }

    fn callback_timed_out(&mut self, reason: &str) {
        self.send(AuthEvent::Note {
            id: self.id,
            text: reason.to_string(),
        });
    }

    fn signing_in(&mut self) -> Result<()> {
        self.exchange();
        Ok(())
    }

    fn poll(&mut self) -> Result<Input> {
        Ok(
            match self.commands.recv_timeout(Duration::from_millis(50)) {
                Ok(Command::Submit(value)) => Input::Submit(value.0),
                Ok(Command::Cancel) | Err(RecvTimeoutError::Disconnected) => Input::Cancel,
                Err(RecvTimeoutError::Timeout) => Input::Waiting,
            },
        )
    }
}
