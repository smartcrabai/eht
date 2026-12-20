//! `eht [workspace]` — the terminal UI (ADR-0016).

use std::process::ExitCode;
use std::sync::Arc;

use eht::app::EhtApp;
use eht::tui::Startup;

fn main() -> ExitCode {
    let mut workspace = None;
    let mut startup = Startup::New;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("eht {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!(
                    "usage: eht [workspace] [--continue] [--resume <session-id>]\n\n\
                     Opens the terminal UI on the workspace (default: the current directory)\n\
                     and starts a session right away. --continue resumes the most recent\n\
                     session of the workspace, --resume the given one (without an id it\n\
                     lists the workspace's sessions and exits)."
                );
                return ExitCode::SUCCESS;
            }
            "--continue" | "-c" => startup = Startup::Continue,
            "--resume" | "-r" => {
                startup = match args.next() {
                    Some(id) => Startup::Resume(id),
                    None => Startup::ListAndExit,
                };
            }
            _ => workspace = Some(std::path::PathBuf::from(arg)),
        }
    }
    let workspace = workspace.unwrap_or_else(|| std::path::PathBuf::from("."));
    let mut telemetry = eht::telemetry::init(open_log());
    let result = run(&workspace, startup);
    telemetry.shutdown();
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
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| home::home_dir().map(|home| home.join(".local/state")))?
        .join("eht");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("eht.log"))
        .ok()
}

fn run(workspace: &std::path::Path, startup: Startup) -> anyhow::Result<()> {
    let workspace = std::path::absolute(workspace)?;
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
