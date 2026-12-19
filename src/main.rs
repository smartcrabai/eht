//! `eht [workspace]` — the terminal UI (ADR-0016).

use std::process::ExitCode;
use std::sync::Arc;

use eht::app::EhtApp;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let workspace = match args.next().as_deref() {
        Some("--version" | "-V") => {
            println!("eht {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            println!(
                "usage: eht [workspace]\n\nOpens the terminal UI on the workspace (default: the current directory)."
            );
            return ExitCode::SUCCESS;
        }
        Some(path) => std::path::PathBuf::from(path),
        None => std::path::PathBuf::from("."),
    };
    let mut telemetry = eht::telemetry::init(open_log());
    let result = run(&workspace);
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

fn run(workspace: &std::path::Path) -> anyhow::Result<()> {
    let workspace = std::path::absolute(workspace)?;
    let (sink, tx, rx) = eht::tui::channel_sink();
    let app = Arc::new(EhtApp::new(sink)?);
    let workspace = app.open_workspace(&workspace.to_string_lossy())?;
    let result = eht::tui::run(&app, workspace, &tx, &rx);
    app.shutdown();
    result
}
