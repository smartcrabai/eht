// EHT desktop entry point.
fn main() {
    let mut telemetry = eht::telemetry::init();
    // ADR-0012: jcode has no custom-tool API, so EHT's tools reach the model
    // only as a stdio MCP server, registered in jcode's `mcp.json` as
    // `<current_exe> mcp-bridge`. `current_exe` is *this* GUI binary, so the
    // subcommand has to be served before anything Tauri-related: without this
    // branch jcode would open a window instead of a tool bridge and the model
    // would silently lose `eht_html` / `eht_question` / `eht_plan`.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "mcp-bridge")
    {
        let result = eht::mcp_bridge::run(None);
        if let Err(e) = &result {
            tracing::error!("EHT mcp-bridge: {e}");
        }
        // `process::exit` skips `Drop`, so flush telemetry explicitly first.
        telemetry.shutdown();
        if result.is_err() {
            std::process::exit(1);
        }
        return;
    }
    fix_path_for_gui();
    // Tauri's event loop exits the process itself, so `run` owns the guard
    // and shuts it down on `RunEvent::Exit`.
    eht_gui::run(telemetry);
}

/// On macOS, GUI apps launched from Finder do not inherit the shell's `PATH`,
/// so `jcode` would simply not be found. Ask a login shell for the real `PATH`
/// and apply it to this process before Tauri starts any threads.
#[cfg(target_os = "macos")]
const PATH_OUTPUT_BEGIN: &str = "__EHT_PATH_BEGIN__";
#[cfg(target_os = "macos")]
const PATH_OUTPUT_END: &str = "__EHT_PATH_END__";

#[cfg(target_os = "macos")]
fn extract_shell_path(stdout: &str) -> Option<String> {
    let start = stdout.rfind(PATH_OUTPUT_BEGIN)? + PATH_OUTPUT_BEGIN.len();
    let end = stdout[start..].find(PATH_OUTPUT_END)? + start;
    let path = stdout[start..end].trim();
    (!path.is_empty()).then(|| path.to_string())
}

#[cfg(target_os = "macos")]
fn fix_path_for_gui() {
    use std::path::PathBuf;

    const MISE_SHIMS: &str = ".local/share/mise/shims";

    fn home_dir() -> Option<PathBuf> {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
    }

    fn prepend_if_missing(paths: &mut Vec<PathBuf>, p: PathBuf) {
        if !paths.contains(&p) {
            paths.insert(0, p);
        }
    }

    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    // Try an interactive login shell first to capture mise/nvm/etc. activated
    // in .zshrc; fall back to login-only when .zshrc is interactive-hostile.
    let print_path = &format!("printf '\\n{PATH_OUTPUT_BEGIN}%s{PATH_OUTPUT_END}\\n' \"$PATH\"");
    let path_from_shell = [
        &["-i", "-l", "-c", print_path.as_str()][..],
        &["-l", "-c", print_path.as_str()][..],
    ]
    .iter()
    .find_map(|args| {
        std::process::Command::new(&shell)
            .args(*args)
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| extract_shell_path(&s))
    });
    if let Some(path) = path_from_shell {
        // Keep mise shims reachable even when `mise activate` runs in
        // non-shim mode, which the login shell's PATH would not expose.
        let mut paths: Vec<PathBuf> = std::env::split_paths(&path).collect();
        if let Some(home) = home_dir() {
            prepend_if_missing(&mut paths, home.join(MISE_SHIMS));
        }
        if let Ok(joined) = std::env::join_paths(&paths) {
            // SAFETY: called at startup, before Tauri spawns any threads.
            unsafe { std::env::set_var("PATH", joined) };
        }
        return;
    }
    // Shell PATH resolution failed: append the usual user-tool directories.
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths: Vec<PathBuf> = std::env::split_paths(&existing).collect();
    for p in &["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"] {
        let pb = PathBuf::from(p);
        if !paths.contains(&pb) {
            paths.push(pb);
        }
    }
    if let Some(home) = home_dir() {
        // Reverse order so MISE_SHIMS ends up first (highest priority).
        for suffix in &[".local/bin", ".cargo/bin", MISE_SHIMS] {
            prepend_if_missing(&mut paths, home.join(suffix));
        }
    }
    if let Ok(joined) = std::env::join_paths(&paths) {
        // SAFETY: called at startup, before Tauri spawns any threads.
        unsafe { std::env::set_var("PATH", joined) };
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::extract_shell_path;

    #[test]
    fn extracts_path_from_noisy_login_shell_output() {
        assert_eq!(
            extract_shell_path(
                "warning: interactive startup\n__EHT_PATH_BEGIN__/opt/bin:/usr/bin__EHT_PATH_END__\n"
            ),
            Some("/opt/bin:/usr/bin".to_string())
        );
        assert_eq!(extract_shell_path("warning only\n"), None);
    }
}

#[cfg(not(target_os = "macos"))]
fn fix_path_for_gui() {}
