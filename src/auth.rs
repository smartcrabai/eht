//! `eht login`, `eht logout` and `eht auth status` (ADR-0026).
//!
//! jcode's credential store is the only one: OAuth and device codes go through
//! the SDK's [`AuthClient`], API keys and logout through the runtime. Keys,
//! codes and tokens are never printed, logged or put into errors.
//!
//! The terminal UI's `/login`, `/logout` and `/auth` run the same rules and
//! flows: only how a flow talks to the user differs ([`LoginUi`]).

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use jcode_sdk::api::{ErrorCode, RuntimeCommand};
use jcode_sdk::{
    AuthClient, AuthFlow, AuthInputKind, AuthOptions, AuthPrompt, AuthResult, ErrorKind,
    JcodeClient, LoginMethod, LoginProvider,
};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use ratatui::crossterm::{execute, terminal};

use crate::jcode::{self, ProviderStatus};

const SHARED_STORE: &str = "This credential store is shared: other tools that use your jcode \
                            logins will be affected too.";

/// Providers `eht logout` cannot remove: the runtime has no entry point.
const NO_LOGOUT: [&str; 5] = ["gemini", "antigravity", "google", "copilot", "jcode"];

/// How the command line names the status command.
const CLI_STATUS: &str = "`eht auth status`";

/// A key, code or pasted URL on its way to jcode; `Debug` never shows it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(pub(crate) String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

pub(crate) fn auth_client() -> AuthClient {
    AuthClient::new(AuthOptions {
        binary: jcode::binary().into(),
        ..AuthOptions::default()
    })
}

/// `eht auth status`: what jcode reports for every configured Provider.
///
/// # Errors
///
/// Returns an error when the jcode CLI cannot report its authentication state.
pub fn status() -> Result<()> {
    for line in status_lines(&jcode::auth_status()?, "eht login") {
        println!("{line}");
    }
    Ok(())
}

/// One line for each Provider with a credential.
pub(crate) fn status_lines(providers: &[ProviderStatus], login_command: &str) -> Vec<String> {
    let lines: Vec<String> = providers
        .iter()
        .filter(|p| is_configured(p))
        .map(|p| format!("{:<20} {:<12} {}", p.id, p.status, p.display_name))
        .collect();
    if lines.is_empty() {
        return vec![format!(
            "Not logged in to any provider. Run: {login_command}"
        )];
    }
    lines
}

/// A credential exists, even if it no longer works.
pub(crate) fn is_configured(provider: &ProviderStatus) -> bool {
    provider.status.trim() != "not_configured"
}

/// `eht login [provider]`.
///
/// # Errors
///
/// Returns an error for an unsupported Provider, a declined or cancelled login,
/// or a login jcode did not complete.
pub fn login(provider: Option<&str>) -> Result<()> {
    let client = auth_client();
    let statuses = jcode::auth_status().ok();
    let provider = match provider {
        Some(input) => resolve_login(&client, input, "`eht login`")?,
        None => pick_provider(&client, statuses.as_deref().unwrap_or_default())?,
    };
    if provider.method != LoginMethod::ApiKey && !std::io::stdin().is_terminal() {
        bail!(
            "signing in to {} needs a terminal; run `eht login {}` in one",
            provider.display_name,
            provider.id
        );
    }
    if may_be_logged_in(statuses.as_deref(), provider.id) {
        confirm(&replace_question(&provider))?;
    }
    match provider.method {
        LoginMethod::ApiKey => login_with_key(&provider),
        LoginMethod::OAuth | LoginMethod::DeviceCode => login_in_browser(&client, &provider),
    }
}

/// Whether a login could overwrite a credential. An unreadable status, and a
/// Provider the status does not name, count as logged in.
pub(crate) fn may_be_logged_in(statuses: Option<&[ProviderStatus]>, id: &str) -> bool {
    !statuses
        .into_iter()
        .flatten()
        .any(|p| p.id == id && !is_configured(p))
}

pub(crate) fn replace_question(provider: &LoginProvider) -> String {
    format!(
        "Replace the stored login for {}, if there is one? {SHARED_STORE}",
        provider.display_name
    )
}

/// Why `eht login` leaves a Provider out, for those jcode itself lists.
fn login_refusal(id: &str) -> Option<&'static str> {
    match id {
        "antigravity" => {
            Some("jcode has no scriptable Antigravity login; run `jcode login antigravity` instead")
        }
        "google" => Some(
            "`google` is jcode's Gmail integration, not a model provider; run \
             `jcode login google` if you need it",
        ),
        _ => None,
    }
}

pub(crate) fn resolve_login(
    client: &AuthClient,
    input: &str,
    list_command: &str,
) -> Result<LoginProvider> {
    // The input is not echoed back: it could be a key typed in the wrong place.
    let provider = client.resolve_provider(input).with_context(|| {
        format!(
            "unsupported provider. Run {list_command} to pick from the list; others may work \
             with `jcode login`"
        )
    })?;
    match login_refusal(provider.id) {
        Some(reason) => bail!(reason),
        None => Ok(provider),
    }
}

/// The Providers a login is offered for.
pub(crate) fn login_providers(client: &AuthClient) -> Vec<LoginProvider> {
    client
        .providers()
        .into_iter()
        .filter(|p| login_refusal(p.id).is_none())
        .collect()
}

fn pick_provider(client: &AuthClient, statuses: &[ProviderStatus]) -> Result<LoginProvider> {
    let providers = login_providers(client);
    for (index, p) in providers.iter().enumerate() {
        let mark = if statuses.iter().any(|s| s.id == p.id && is_configured(s)) {
            " (logged in)"
        } else {
            ""
        };
        println!("{:>3}) {}: {}{mark}", index + 1, p.display_name, p.detail);
    }
    let answer = read_line("Provider number: ")?;
    answer
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|n| providers.get(n.checked_sub(1)?).copied())
        .context("no provider selected; nothing changed")
}

fn read_line(prompt: &str) -> Result<String> {
    let mut out = std::io::stdout();
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    if !std::io::stdin().is_terminal() || !line.ends_with('\n') {
        println!();
    }
    Ok(line)
}

/// `[y/N]`. Anything but yes, including EOF, declines; Ctrl+C ends the process.
fn confirm(question: &str) -> Result<()> {
    let answer = read_line(&format!("{question}\nContinue? [y/N] "))?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        bail!("cancelled; nothing changed")
    }
}

fn login_with_key(provider: &LoginProvider) -> Result<()> {
    let client = jcode::connect_shared_runtime()?;
    let prompt = format!("API key for {} (input hidden): ", provider.display_name);
    let key = if std::io::stdin().is_terminal() {
        let terminal = HiddenInput::start()?;
        terminal.print(&prompt)?;
        let mut line = String::new();
        loop {
            match terminal.poll(&mut line)? {
                Edit::Submit => break line,
                Edit::Cancel => bail!("cancelled; nothing changed"),
                Edit::Waiting => {}
            }
        }
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    println!("{}", save_api_key(&client, provider, &key)?);
    Ok(())
}

/// Store `key` for `provider`; returns what to tell the user.
pub(crate) fn save_api_key(
    client: &JcodeClient,
    provider: &LoginProvider,
    key: &str,
) -> Result<String> {
    let key = key.trim();
    if key.is_empty() {
        bail!("no API key entered; nothing changed");
    }
    client
        .set_api_key(provider.id, key)
        .map_err(|error| anyhow!(error.to_string().replace(key, "[redacted]")))
        .context("could not save the API key")?;
    Ok(format!("Saved the API key for {}.", provider.display_name))
}

/// What a waiting browser or device login asks of the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// Approval of the device code on the provider's page.
    Device,
    /// The browser redirect, or a pasted code or URL.
    Paste {
        /// The redirect can arrive by itself.
        listener: bool,
    },
}

/// What the user did while a login waits.
pub(crate) enum Input {
    Waiting,
    /// The hidden input was entered.
    Submit(String),
    Cancel,
}

/// How [`browser_login`] talks to the user.
pub(crate) trait LoginUi {
    /// How this surface names the status command.
    fn status_command(&self) -> &'static str;
    /// Before the flow asks jcode for its URL, which can block for long:
    /// keep a clone of `flow` to cancel that.
    fn started(&mut self, _flow: &AuthFlow) -> Result<()> {
        Ok(())
    }
    /// Show where to sign in. Called before the browser is opened.
    fn show(&mut self, prompt: &AuthPrompt) -> Result<()>;
    /// Say what is waited for now.
    fn waiting(&mut self, wait: Wait) -> Result<()>;
    /// The browser redirect arrived and its token exchange has started.
    fn redirected(&mut self) {}
    /// Waiting for the redirect gave up; pasting still works.
    fn callback_timed_out(&mut self, _reason: &str) {}
    /// The pasted value is being exchanged.
    fn signing_in(&mut self) -> Result<()>;
    /// Wait briefly for what the user does next.
    fn poll(&mut self) -> Result<Input>;
}

/// The command line: prints, and reads the hidden input in raw mode.
#[derive(Default)]
struct CliLogin {
    /// Raw mode, from the moment there is something to show.
    terminal: Option<HiddenInput>,
    line: String,
}

impl CliLogin {
    fn terminal(&mut self) -> Result<&HiddenInput> {
        if self.terminal.is_none() {
            self.terminal = Some(HiddenInput::start()?);
        }
        self.terminal.as_ref().context("no terminal")
    }
}

impl LoginUi for CliLogin {
    fn status_command(&self) -> &'static str {
        CLI_STATUS
    }

    fn show(&mut self, prompt: &AuthPrompt) -> Result<()> {
        let terminal = self.terminal()?;
        terminal.print(&format!("Open this URL to sign in:\n{}\n", prompt.auth_url))?;
        if let Some(code) = &prompt.user_code {
            terminal.print(&format!("Enter this code there: {code}\n"))?;
        }
        Ok(())
    }

    fn waiting(&mut self, wait: Wait) -> Result<()> {
        let terminal = self.terminal()?;
        match wait {
            Wait::Device => terminal.print("Waiting for approval (Ctrl+C to cancel)...\n"),
            Wait::Paste { listener } => {
                if listener {
                    terminal.print(
                        "Waiting for the browser. If it cannot reach this machine, paste the \
                         URL it was sent to.\n",
                    )?;
                }
                terminal.print("Paste here and press Enter (input hidden, Ctrl+C to cancel): ")
            }
        }
    }

    fn signing_in(&mut self) -> Result<()> {
        self.terminal()?.print("\nSigning in...\n")
    }

    fn poll(&mut self) -> Result<Input> {
        let terminal = self.terminal.as_ref().context("no terminal")?;
        Ok(match terminal.poll(&mut self.line)? {
            Edit::Waiting => Input::Waiting,
            // Enter on nothing submits nothing.
            Edit::Submit if self.line.is_empty() => Input::Waiting,
            Edit::Submit => Input::Submit(std::mem::take(&mut self.line)),
            Edit::Cancel => Input::Cancel,
        })
    }
}

/// What a worker thread reports.
enum Done {
    /// The browser redirect arrived; its token exchange has started.
    Redirected,
    Callback(jcode_sdk::Result<AuthResult>),
    Submitted(jcode_sdk::Result<AuthResult>),
}

fn login_in_browser(client: &AuthClient, provider: &LoginProvider) -> Result<()> {
    let result = {
        // Dropped before the outcome is printed: that leaves raw mode.
        let mut ui = CliLogin::default();
        browser_login(client, provider, &mut ui)?
    };
    for line in logged_in_lines(provider, result, CLI_STATUS) {
        println!("{line}");
    }
    Ok(())
}

/// What a completed browser or device login says.
pub(crate) fn logged_in_lines(
    provider: &LoginProvider,
    result: AuthResult,
    status_command: &str,
) -> Vec<String> {
    let mut lines = vec![format!("Logged in to {}.", provider.display_name)];
    if result.validation_warning {
        lines.push(format!(
            "Warning: the credential was saved, but jcode could not verify it. Check with \
             {status_command} before relying on it."
        ));
    }
    lines
}

/// An OAuth or device-code login. Blocks until it is over, so never run it on
/// a UI thread.
pub(crate) fn browser_login(
    client: &AuthClient,
    provider: &LoginProvider,
    ui: &mut dyn LoginUi,
) -> Result<AuthResult> {
    let flow = client.begin(provider.id, None)?;
    let result = ui.started(&flow).and_then(|()| {
        let prompt = flow.start()?;
        finish_login(&flow, &prompt, ui)
    });
    // Removes jcode's pending login state; a no-op for the stored credential.
    if result.is_err() {
        let _ = flow.cancel();
    }
    result
}

/// Show the URL and wait for the browser redirect, the pasted value or the
/// device approval, whichever this login uses.
fn finish_login(flow: &AuthFlow, prompt: &AuthPrompt, ui: &mut dyn LoginUi) -> Result<AuthResult> {
    ui.show(prompt)?;
    crate::browser::open(&prompt.auth_url);

    let (tx, rx) = mpsc::channel();
    let kind = prompt.input_kind;
    let device = kind == AuthInputKind::DeviceCode;
    // Token exchanges under way: the pasted value's or the device's, and the
    // browser redirect's once it has arrived. The first success wins.
    let mut exchanges = u8::from(device);
    let mut pasted = false;
    let mut redirected = false;
    if device {
        ui.waiting(Wait::Device)?;
        let (flow, tx) = (flow.clone(), tx.clone());
        std::thread::spawn(move || tx.send(Done::Submitted(flow.complete_device())));
    } else {
        let listener = flow.has_callback_listener();
        if listener {
            let (flow, tx) = (flow.clone(), tx.clone());
            std::thread::spawn(move || {
                let progress = tx.clone();
                let result = flow.wait_for_callback_with_progress(move || {
                    let _ = progress.send(Done::Redirected);
                });
                tx.send(Done::Callback(result))
            });
        }
        ui.waiting(Wait::Paste { listener })?;
    }

    // Set once the user cancels, to read what has already been reported first.
    let mut cancelling = false;
    loop {
        match rx.try_recv() {
            Ok(Done::Redirected) => {
                redirected = true;
                exchanges += 1;
                ui.redirected();
                continue;
            }
            Ok(Done::Callback(Ok(result)) | Done::Submitted(Ok(result))) => return Ok(result),
            Ok(Done::Submitted(Err(error))) => {
                exchanges -= 1;
                if exchanges == 0 {
                    return Err(error.into());
                }
            }
            Ok(Done::Callback(Err(error))) => {
                if redirected {
                    exchanges -= 1;
                    if exchanges == 0 {
                        return Err(error.into());
                    }
                // A pasted value decides for itself, and after a timeout the
                // URL can still be pasted.
                } else if !pasted {
                    if error.kind != ErrorKind::Timeout {
                        return Err(error.into());
                    }
                    ui.callback_timed_out(&error.to_string());
                }
            }
            Err(_) => {}
        }
        if cancelling {
            if exchanges > 0 {
                bail!(
                    "cancelled. The sign-in may already have been saved; check {}",
                    ui.status_command()
                );
            }
            bail!("cancelled; nothing changed");
        }
        match ui.poll()? {
            Input::Cancel => cancelling = true,
            Input::Submit(value) if !device && !pasted && !redirected => {
                pasted = true;
                exchanges += 1;
                ui.signing_in()?;
                let (flow, tx) = (flow.clone(), tx.clone());
                std::thread::spawn(move || {
                    let code = kind == AuthInputKind::AuthCode
                        || kind == AuthInputKind::AuthCodeOrCallbackUrl
                            && !value.starts_with("http");
                    tx.send(Done::Submitted(if code {
                        flow.submit_code(&value)
                    } else {
                        flow.submit_callback(&value)
                    }))
                });
            }
            Input::Submit(_) | Input::Waiting => {}
        }
    }
}

/// What one terminal event did to a hidden input.
pub(crate) enum Edit {
    Waiting,
    Submit,
    Cancel,
}

/// Collect `event` into `line`, which is never shown. Keys, codes and URLs
/// hold no whitespace, so wrapped pastes are joined.
pub(crate) fn edit_hidden(line: &mut String, event: &Event) -> Edit {
    let visible = |c: &char| !c.is_whitespace() && !c.is_control();
    match event {
        Event::Paste(text) => line.extend(text.chars().filter(visible)),
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let control = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Char('c' | 'd') if control => return Edit::Cancel,
                // A pasted newline is Ctrl+J where bracketed paste is off.
                KeyCode::Char('j') if control => return Edit::Submit,
                KeyCode::Char('u') if control => line.clear(),
                KeyCode::Char(c) if !control && visible(&c) => line.push(c),
                KeyCode::Backspace => {
                    line.pop();
                }
                KeyCode::Enter => return Edit::Submit,
                _ => {}
            }
        }
        _ => {}
    }
    Edit::Waiting
}

/// Raw mode: nothing typed or pasted is shown, and Ctrl+C arrives as a key.
/// Dropping it restores the terminal on every path, panics included.
struct HiddenInput;

#[expect(clippy::unused_self, reason = "only usable while raw mode is on")]
impl HiddenInput {
    fn start() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        Ok(guard)
    }

    /// Raw mode does not return the carriage on a newline.
    fn print(&self, text: &str) -> Result<()> {
        let mut out = std::io::stdout();
        write!(out, "{}", text.replace('\n', "\r\n"))?;
        out.flush()?;
        Ok(())
    }

    /// Wait briefly for input, collecting it into `line`.
    fn poll(&self, line: &mut String) -> Result<Edit> {
        if !event::poll(Duration::from_millis(50))? {
            return Ok(Edit::Waiting);
        }
        Ok(edit_hidden(line, &event::read()?))
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
        let _ = terminal::disable_raw_mode();
        println!();
    }
}

/// `eht logout <provider>`.
///
/// # Errors
///
/// Returns an error for a Provider that cannot be logged out, a declined
/// confirmation, a jcode too old to log out, or an incomplete removal.
pub fn logout(input: &str) -> Result<()> {
    let id = logout_target(&auth_client(), input, jcode::auth_status, CLI_STATUS)?;
    confirm(&logout_question(&id))?;
    remove_credential(&id, &mut |line| println!("{line}"))
}

/// The id to log out of for `input`; refuses a Provider that cannot be.
/// `statuses` is asked only for a name jcode cannot log in to from a script.
pub(crate) fn logout_target(
    client: &AuthClient,
    input: &str,
    statuses: impl FnOnce() -> Result<Vec<ProviderStatus>>,
    status_command: &str,
) -> Result<String> {
    let id = match client.resolve_provider(input) {
        Some(provider) => provider.id.to_string(),
        // jcode can remove more than it can log in to from a script.
        None => statuses()?
            .into_iter()
            .find(|p| p.id == input)
            .map(|p| p.id)
            .with_context(|| format!("unknown provider; see {status_command}"))?,
    };
    if !can_log_out(&id) {
        bail!(
            "jcode has no way to remove the {id} credential; revoke or remove it with the \
             application or account that owns it"
        );
    }
    Ok(id)
}

pub(crate) fn can_log_out(id: &str) -> bool {
    !NO_LOGOUT.contains(&id)
}

pub(crate) fn logout_question(id: &str) -> String {
    let everything = match id {
        "claude" | "openai" => " This removes all of its accounts and the saved API key.",
        _ => "",
    };
    format!("Log out of {id}?{everything} {SHARED_STORE}")
}

/// Remove the credential of `id`, reporting what happened to `say`.
pub(crate) fn remove_credential(id: &str, say: &mut dyn FnMut(String)) -> Result<()> {
    let client = jcode::connect_shared_runtime()?;
    // Runtime commands run in a session; give this one an empty directory.
    let dir = tempfile::tempdir()?;
    let session = client.create_session(Some(dir.path().to_string_lossy().into_owned()))?;
    let output = client.runtime_command(
        &session.session_id,
        RuntimeCommand::Logout,
        vec![id.to_string(), "confirm".to_string()],
    );
    // Best effort: jcode does not keep a session that never had a message.
    let _ = client.archive_session(&session.session_id);
    let output = match output {
        Err(error) if error.kind == ErrorKind::Harness(ErrorCode::UnknownRequest) => bail!(
            "`eht logout` needs jcode 1.0.0 or later. Update jcode, run `jcode server reload`, \
             then try again. Nothing was removed"
        ),
        other => other?,
    };
    say(output.message);
    if let Some(note) = leftover_backup(id) {
        say(note);
    }
    client.notify_auth_changed(id)?;
    let errors = output.data["errors"].as_array();
    if let Some(errors) = errors.filter(|errors| !errors.is_empty()) {
        let errors: Vec<String> = errors
            .iter()
            .map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_string))
            .collect();
        bail!("logout was incomplete: {}", errors.join("; "));
    }
    Ok(())
}

/// Where jcode keeps its config and logins.
pub(crate) fn jcode_home() -> Option<PathBuf> {
    std::env::var_os("JCODE_HOME")
        .map(PathBuf::from)
        .or_else(|| home::home_dir().map(|home| home.join(".jcode")))
}

/// jcode copies a credential file to `.bak` before rewriting it, so removed
/// OAuth tokens stay in the copy. Only report it: the file is jcode's.
fn leftover_backup(id: &str) -> Option<String> {
    let name = match id {
        "openai" => "openai-auth.bak",
        "claude" => "auth.bak",
        _ => return None,
    };
    let path = jcode_home()
        .map(|dir| dir.join(name))
        .filter(|path| path.exists())?;
    Some(format!(
        "jcode keeps a backup copy that can still hold the removed tokens: {}\n\
         Delete it if they must be gone.",
        path.display()
    ))
}
