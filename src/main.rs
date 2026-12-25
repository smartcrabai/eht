//! `eht [workspace]` — the terminal UI (ADR-0016) — and the `login`, `logout`
//! and `auth status` commands (ADR-0026).

use std::process::ExitCode;
use std::sync::Arc;

use eht::app::EhtApp;
use eht::tui::Startup;

const USAGE: &str = "usage: eht [workspace] [--continue] [--resume <session-id>]
       eht login [provider]
       eht logout <provider>
       eht auth status

Opens the terminal UI on the workspace (default: the current directory)
and starts a session right away. --continue resumes the most recent
session of the workspace, --resume the given one (without an id it
lists the workspace's sessions and exits).

login, logout and auth status manage jcode's own credential store. For a
directory with one of those names, use `eht ./login`.";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Version,
    Help,
    Login(Option<String>),
    Logout(String),
    AuthStatus,
    Open(std::path::PathBuf, Startup),
}

/// The error never repeats an argument: one could be a mistyped API key.
fn parse(args: impl IntoIterator<Item = String>) -> Result<Command, &'static str> {
    let mut workspace = None;
    let mut startup = Startup::New;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => return Ok(Command::Version),
            "--help" | "-h" => return Ok(Command::Help),
            "--continue" | "-c" => startup = Startup::Continue,
            "--resume" | "-r" => {
                startup = match args.next() {
                    Some(id) => Startup::Resume(id),
                    None => Startup::ListAndExit,
                };
            }
            "login" | "logout" | "auth" if workspace.is_none() && startup == Startup::New => {
                return parse_auth(&arg, args.collect());
            }
            _ => workspace = Some(std::path::PathBuf::from(arg)),
        }
    }
    let workspace = workspace.unwrap_or_else(|| std::path::PathBuf::from("."));
    Ok(Command::Open(workspace, startup))
}

fn parse_auth(command: &str, rest: Vec<String>) -> Result<Command, &'static str> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(Command::Help);
    }
    if rest.iter().any(|arg| arg.starts_with('-')) || rest.len() > 1 {
        return Err("unexpected argument (API keys are never passed as arguments)");
    }
    match (command, rest.into_iter().next()) {
        ("login", provider) => Ok(Command::Login(provider)),
        ("logout", Some(provider)) => Ok(Command::Logout(provider)),
        ("logout", None) => Err("usage: eht logout <provider>"),
        (_, Some(word)) if word == "status" => Ok(Command::AuthStatus),
        _ => Err("usage: eht auth status"),
    }
}

fn main() -> ExitCode {
    let result = match parse(std::env::args().skip(1)) {
        Ok(Command::Version) => {
            println!("eht {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Ok(Command::Help) => {
            println!("{USAGE}");
            Ok(())
        }
        Ok(Command::Login(provider)) => eht::auth::login(provider.as_deref()),
        Ok(Command::Logout(provider)) => eht::auth::logout(&provider),
        Ok(Command::AuthStatus) => eht::auth::status(),
        Ok(Command::Open(workspace, startup)) => {
            let mut telemetry = eht::telemetry::init(open_log());
            let result = run(&workspace, startup);
            telemetry.shutdown();
            result
        }
        Err(usage) => Err(anyhow::anyhow!(usage)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("eht: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// `$XDG_STATE_HOME/eht/eht.log`, else `~/.local/state/eht/eht.log`. Logs
/// cannot go to stderr while the UI owns the terminal; without a writable
/// state directory they are dropped.
fn open_log() -> Option<std::fs::File> {
    let dir = eht::dirs::state_root()?;
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("eht.log"))
        .ok()
}

fn run(workspace: &std::path::Path, startup: Startup) -> anyhow::Result<()> {
    let workspace = std::path::absolute(workspace)?;
    // Before anything starts or contacts jcode (ADR-0029).
    eht::trust::confirm_at_terminal(&workspace)?;
    // Declared first, so that it also acts when a panic unwinds past the app.
    let _monitors = eht::monitor::kill_on_exit();
    let (sink, tx, rx) = eht::tui::channel_sink();
    let app = Arc::new(EhtApp::new(sink)?);
    let workspace = app.open_workspace(&workspace.to_string_lossy())?;
    let startup = resolve_startup(&app, &workspace, startup);
    let result = eht::tui::run(&app, workspace, startup, &tx, &rx);
    app.shutdown();
    result
}

/// Map the CLI startup onto the stored sessions: `--continue` picks the most
/// recent session of this workspace, a bare `--resume` lists them and exits,
/// and a missing target falls back to a fresh session with a notice.
fn resolve_startup(app: &EhtApp, workspace: &str, startup: Startup) -> Startup {
    match startup {
        Startup::ListAndExit => {
            if let Some(line) = app.take_import_line() {
                eprintln!("eht: {line}");
            }
            let mut sessions: Vec<_> = app
                .list_sessions()
                .into_iter()
                .filter(|session| session.workspace.path.to_string_lossy() == workspace)
                .collect();
            sessions.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            if sessions.is_empty() {
                println!("no sessions stored for {workspace}");
            } else {
                for session in &sessions {
                    println!(
                        "{}\t{}\t{}",
                        session.id, session.created_at, session.provider
                    );
                }
            }
            std::process::exit(0);
        }
        Startup::Continue => {
            let latest = app
                .list_sessions()
                .into_iter()
                .filter(|session| session.workspace.path.to_string_lossy() == workspace)
                .max_by(|a, b| a.created_at.cmp(&b.created_at));
            match latest {
                Some(session) => Startup::Resume(session.id),
                // Nothing to continue: fall back to a fresh session, mirroring
                // a first run in this workspace.
                None => Startup::New,
            }
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, Startup, parse};

    fn parsed(line: &str) -> Result<Command, &'static str> {
        parse(line.split_whitespace().map(str::to_string))
    }

    #[test]
    fn auth_commands_take_precedence_over_workspace_names() {
        assert_eq!(parsed("login"), Ok(Command::Login(None)));
        assert_eq!(
            parsed("login claude"),
            Ok(Command::Login(Some("claude".into())))
        );
        assert_eq!(
            parsed("logout openai"),
            Ok(Command::Logout("openai".into()))
        );
        assert_eq!(parsed("auth status"), Ok(Command::AuthStatus));
        assert_eq!(parsed("login --help"), Ok(Command::Help));
        assert_eq!(
            parsed("./login"),
            Ok(Command::Open("./login".into(), Startup::New))
        );
        assert!(parsed("logout").is_err());
        assert!(parsed("auth").is_err());
    }

    #[test]
    fn a_key_passed_as_an_argument_is_refused_without_repeating_it() {
        for line in ["login openrouter sk-secret", "login --api-key=sk-secret"] {
            let error = parsed(line).err().unwrap_or_default();
            assert!(
                !error.is_empty() && !error.contains("sk-secret"),
                "{line}: {error}"
            );
        }
    }
}
