//! `eht login`, `eht logout` and `eht auth status` (ADR-0026).
//!
//! jcode's credential store is the only one: OAuth and device codes go through
//! the SDK's [`AuthClient`], API keys and logout through the runtime. Keys,
//! codes and tokens are never printed, logged or put into errors.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use jcode_sdk::api::{ErrorCode, RuntimeCommand};
use jcode_sdk::{
    AuthClient, AuthFlow, AuthInputKind, AuthOptions, AuthPrompt, AuthResult, ErrorKind,
    LoginMethod, LoginProvider,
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

fn auth_client() -> AuthClient {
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
    let providers = jcode::auth_status()?;
    let configured: Vec<&ProviderStatus> = providers.iter().filter(|p| is_configured(p)).collect();
    if configured.is_empty() {
        println!("Not logged in to any provider. Run: eht login");
    }
    for p in configured {
        println!("{:<20} {:<12} {}", p.id, p.status, p.display_name);
    }
    Ok(())
}

/// A credential exists, even if it no longer works.
fn is_configured(provider: &ProviderStatus) -> bool {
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
        Some(input) => resolve_login(&client, input)?,
        None => pick_provider(&client, statuses.as_deref().unwrap_or_default())?,
    };
    if provider.method != LoginMethod::ApiKey && !std::io::stdin().is_terminal() {
        bail!(
            "signing in to {} needs a terminal; run `eht login {}` in one",
            provider.display_name,
            provider.id
        );
    }
    // An unreadable status counts as logged in: ask before overwriting.
    let logged_out = statuses
        .iter()
        .flatten()
        .any(|p| p.id == provider.id && !is_configured(p));
    if !logged_out {
        confirm(&format!(
            "Replace the stored login for {}, if there is one? {SHARED_STORE}",
            provider.display_name
        ))?;
    }
    match provider.method {
        LoginMethod::ApiKey => login_with_key(&provider),
        LoginMethod::OAuth | LoginMethod::DeviceCode => login_in_browser(&client, &provider),
    }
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

fn resolve_login(client: &AuthClient, input: &str) -> Result<LoginProvider> {
    // The input is not echoed back: it could be a key typed in the wrong place.
    let provider = client.resolve_provider(input).context(
        "unsupported provider. Run `eht login` to pick from the list; others may work with \
         `jcode login`",
    )?;
    match login_refusal(provider.id) {
        Some(reason) => bail!(reason),
        None => Ok(provider),
    }
}

fn pick_provider(client: &AuthClient, statuses: &[ProviderStatus]) -> Result<LoginProvider> {
    let providers: Vec<LoginProvider> = client
        .providers()
        .into_iter()
        .filter(|p| login_refusal(p.id).is_none())
        .collect();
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
                Input::Submit => break line,
                Input::Cancel => bail!("cancelled; nothing changed"),
                Input::Waiting => {}
            }
        }
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    let key = key.trim();
    if key.is_empty() {
        bail!("no API key entered; nothing changed");
    }
    client
        .set_api_key(provider.id, key)
        .map_err(|error| anyhow!(error.to_string().replace(key, "[redacted]")))
        .context("could not save the API key")?;
    println!("Saved the API key for {}.", provider.display_name);
    Ok(())
}

/// What a worker thread reports.
enum Done {
    /// The browser redirect arrived; its token exchange has started.
    Redirected,
    Callback(jcode_sdk::Result<AuthResult>),
    Submitted(jcode_sdk::Result<AuthResult>),
}

fn login_in_browser(client: &AuthClient, provider: &LoginProvider) -> Result<()> {
    let flow = client.begin(provider.id, None)?;
    let result = flow
        .start()
        .map_err(anyhow::Error::from)
        .and_then(|prompt| finish_login(&flow, &prompt));
    // Removes jcode's pending login state; a no-op for the stored credential.
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            let _ = flow.cancel();
            return Err(error);
        }
    };
    println!("Logged in to {}.", provider.display_name);
    if result.validation_warning {
        println!(
            "Warning: the credential was saved, but jcode could not verify it. Check with \
             `eht auth status` before relying on it."
        );
    }
    Ok(())
}

/// Show the URL and wait for the browser redirect, the pasted value or the
/// device approval, whichever this login uses.
fn finish_login(flow: &AuthFlow, prompt: &AuthPrompt) -> Result<AuthResult> {
    let terminal = HiddenInput::start()?;
    terminal.print(&format!("Open this URL to sign in:\n{}\n", prompt.auth_url))?;
    if let Some(code) = &prompt.user_code {
        terminal.print(&format!("Enter this code there: {code}\n"))?;
    }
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
        terminal.print("Waiting for approval (Ctrl+C to cancel)...\n")?;
        let (flow, tx) = (flow.clone(), tx.clone());
        std::thread::spawn(move || tx.send(Done::Submitted(flow.complete_device())));
    } else {
        if flow.has_callback_listener() {
            let (flow, tx) = (flow.clone(), tx.clone());
            std::thread::spawn(move || {
                let progress = tx.clone();
                let result = flow.wait_for_callback_with_progress(move || {
                    let _ = progress.send(Done::Redirected);
                });
                tx.send(Done::Callback(result))
            });
            terminal.print(
                "Waiting for the browser. If it cannot reach this machine, paste the URL it \
                 was sent to.\n",
            )?;
        }
        terminal.print("Paste here and press Enter (input hidden, Ctrl+C to cancel): ")?;
    }

    let mut line = String::new();
    loop {
        match rx.try_recv() {
            Ok(Done::Redirected) => {
                redirected = true;
                exchanges += 1;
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
                } else if !pasted && error.kind != ErrorKind::Timeout {
                    return Err(error.into());
                }
            }
            Err(_) => {}
        }
        match terminal.poll(&mut line)? {
            Input::Cancel if exchanges > 0 => {
                bail!("cancelled. The sign-in may already have been saved; check `eht auth status`")
            }
            Input::Cancel => bail!("cancelled; nothing changed"),
            Input::Submit if !device && !pasted && !redirected && !line.is_empty() => {
                pasted = true;
                exchanges += 1;
                terminal.print("\nSigning in...\n")?;
                let value = std::mem::take(&mut line);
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
            Input::Submit | Input::Waiting => {}
        }
    }
}

enum Input {
    Waiting,
    Submit,
    Cancel,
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

    /// Wait briefly for input, collecting it into `line`. Keys, codes and URLs
    /// hold no whitespace, so wrapped pastes are joined.
    fn poll(&self, line: &mut String) -> Result<Input> {
        let visible = |c: &char| !c.is_whitespace() && !c.is_control();
        if !event::poll(Duration::from_millis(50))? {
            return Ok(Input::Waiting);
        }
        match event::read()? {
            Event::Paste(text) => line.extend(text.chars().filter(visible)),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('c' | 'd') if control => return Ok(Input::Cancel),
                    // A pasted newline is Ctrl+J where bracketed paste is off.
                    KeyCode::Char('j') if control => return Ok(Input::Submit),
                    KeyCode::Char('u') if control => line.clear(),
                    KeyCode::Char(c) if !control && visible(&c) => line.push(c),
                    KeyCode::Backspace => {
                        line.pop();
                    }
                    KeyCode::Enter => return Ok(Input::Submit),
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(Input::Waiting)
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
    let id = match auth_client().resolve_provider(input) {
        Some(provider) => provider.id.to_string(),
        // jcode can remove more than it can log in to from a script.
        None => jcode::auth_status()?
            .into_iter()
            .find(|p| p.id == input)
            .map(|p| p.id)
            .context("unknown provider; see `eht auth status`")?,
    };
    if NO_LOGOUT.contains(&id.as_str()) {
        bail!(
            "jcode has no way to remove the {id} credential; revoke or remove it with the \
             application or account that owns it"
        );
    }
    let everything = match id.as_str() {
        "claude" | "openai" => " This removes all of its accounts and the saved API key.",
        _ => "",
    };
    confirm(&format!("Log out of {id}?{everything} {SHARED_STORE}"))?;
    remove_credential(&id)
}

fn remove_credential(id: &str) -> Result<()> {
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
    println!("{}", output.message);
    print_leftover_backup(id);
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

/// jcode copies a credential file to `.bak` before rewriting it, so removed
/// OAuth tokens stay in the copy. Only report it: the file is jcode's.
fn print_leftover_backup(id: &str) {
    let name = match id {
        "openai" => "openai-auth.bak",
        "claude" => "auth.bak",
        _ => return,
    };
    let jcode_home = std::env::var_os("JCODE_HOME")
        .map(PathBuf::from)
        .or_else(|| home::home_dir().map(|home| home.join(".jcode")));
    if let Some(path) = jcode_home
        .map(|dir| dir.join(name))
        .filter(|path| path.exists())
    {
        println!(
            "jcode keeps a backup copy that can still hold the removed tokens: {}\n\
             Delete it if they must be gone.",
            path.display()
        );
    }
}
