//! On-disk locations EHT owns.
//!
//! ADR-0013: EHT never reads or writes the user's `~/.jcode`. Its jcode home
//! is a dedicated directory so EHT's `mcp.json` registration, credentials and
//! session files cannot pollute (or be shadowed by) the user's own jcode TUI.

use std::path::PathBuf;

use anyhow::{Context, Result};

/// Directory name under the platform data root.
const APP_DIR: &str = "eht";

/// Directory holding the dedicated `JCODE_HOME`.
const JCODE_HOME_DIR: &str = "jcode-home";

/// Platform data directory for EHT, created on demand by callers.
///
/// macOS: `~/Library/Application Support/eht`.
/// Elsewhere: `$XDG_DATA_HOME/eht`, else `~/.local/share/eht`.
///
/// # Errors
///
/// Returns an error when the home directory cannot be resolved.
pub fn data_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("EHT_DATA_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    let home = home::home_dir().context("could not resolve the home directory")?;
    if cfg!(target_os = "macos") {
        return Ok(home
            .join("Library")
            .join("Application Support")
            .join(APP_DIR));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join(APP_DIR));
    }
    Ok(home.join(".local").join("share").join(APP_DIR))
}

/// EHT's dedicated `JCODE_HOME` (ADR-0013).
///
/// # Errors
///
/// Returns an error when [`data_dir`] fails.
pub fn jcode_home() -> Result<PathBuf> {
    Ok(data_dir()?.join(JCODE_HOME_DIR))
}
