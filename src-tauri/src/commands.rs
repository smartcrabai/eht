//! The Tauri command surface: thin DTO adapters over `eht::app::EhtApp`.
//!
//! Every command name is `snake_case` and is invoked by `ui/app.js` under that
//! exact string; renaming one is a frontend-visible break.
//!
//! Tauri deserializes every command argument from the IPC payload, so the
//! handlers must take owned values; `needless_pass_by_value` does not apply.
#![allow(
    clippy::needless_pass_by_value,
    reason = "tauri deserializes command arguments into owned values"
)]

use std::fmt::Display;

use eht::app::{ProviderView, SessionView};
use eht::domain::magic_words::MAGIC_WORDS;
use eht::plan_mode::PlanModeResult;
use eht::types::{ReasoningEffort, VisibilityCategory, VisibilityMode, VisibilitySettings};
use serde_json::{Value, json};
use tauri::State;
use tauri_plugin_dialog::DialogExt;

use crate::state::AppState;

/// Environment override for the folder picker, kept from the Deno build's
/// `--e2e` hook so the desktop end-to-end run never opens a native dialog.
const E2E_WORKSPACE_ENV: &str = "EHT_E2E_WORKSPACE";

fn error(e: impl Display) -> String {
    e.to_string()
}

/// The synthetic `auto` selection followed by every Provider jcode reports, with EHT's capability flags attached.
#[tauri::command]
#[must_use]
pub fn list_providers(state: State<'_, AppState>) -> Vec<ProviderView> {
    state.app.list_providers()
}

/// Distinct absolute Workspace paths represented by the currently known Sessions, in first-seen order.
#[tauri::command]
#[must_use]
pub fn list_workspaces(state: State<'_, AppState>) -> Vec<String> {
    state.app.list_workspaces()
}

/// Native folder picker; `None` when the user cancels.
///
/// `EHT_E2E_WORKSPACE` short-circuits the dialog for automated runs.
#[tauri::command]
#[must_use]
pub fn pick_workspace(app: tauri::AppHandle) -> Option<String> {
    if let Some(path) = std::env::var(E2E_WORKSPACE_ENV)
        .ok()
        .filter(|path| !path.is_empty())
    {
        return Some(path);
    }
    // Commands run off the main thread, which is what the blocking variant
    // requires; the modal keeps the webview from racing a second picker.
    app.dialog()
        .file()
        .blocking_pick_folder()
        .and_then(|folder| folder.into_path().ok())
        .map(|path| path.to_string_lossy().into_owned())
}

/// Registers a workspace and loads its session index.
///
/// # Errors
/// Fails for a blank or non-absolute path, or an unreadable or corrupt existing
/// `.eht/sessions.json` index.
#[tauri::command]
pub fn open_workspace(state: State<'_, AppState>, path: String) -> Result<Value, String> {
    let path = state.app.open_workspace(&path).map_err(error)?;
    Ok(json!({ "path": path }))
}

/// Every known session, newest state included.
#[tauri::command]
#[must_use]
pub fn list_sessions(state: State<'_, AppState>) -> Vec<SessionView> {
    state.app.list_sessions()
}

/// Creates a persistent SDK Session and stores its native id in EHT's index.
///
/// # Errors
/// Fails for blank arguments, an unknown or unauthenticated Provider, SDK
/// session creation failure, or an unwritable Session index. Provider binding
/// is not supported by jcode-sdk v0.88.0.
#[tauri::command]
pub fn create_session(
    state: State<'_, AppState>,
    provider: String,
    workspace_path: String,
) -> Result<SessionView, String> {
    state
        .app
        .create_session(&provider, &workspace_path)
        .map_err(error)
}

/// Attaches to the stored native jcode session through the SDK (ADR-0001).
///
/// # Errors
/// Fails when the session is unknown or its native ref cannot be attached.
#[tauri::command]
pub fn resume_session(state: State<'_, AppState>, session_id: String) -> Result<Value, String> {
    state.app.resume_session(&session_id).map_err(error)?;
    Ok(json!({ "ok": true }))
}

/// Replays Sessions and pending questions after the webview reconnects.
#[tauri::command]
pub fn stream_reconnected(state: State<'_, AppState>) {
    state.app.stream_reconnected();
}

/// Starts one SDK-driven turn; streamed output arrives through EHT events.
///
/// # Errors
/// Fails when the session is unknown, already running, or Fast mode is enabled
/// even though the SDK cannot apply it.
#[tauri::command]
pub fn send_prompt(
    state: State<'_, AppState>,
    session_id: String,
    text: String,
) -> Result<Value, String> {
    state.app.send_prompt(&session_id, &text).map_err(error)?;
    Ok(json!({ "ok": true }))
}

/// Requests cancellation of the running SDK turn.
///
/// # Errors
/// Fails when the session is unknown.
#[tauri::command]
pub fn interrupt(state: State<'_, AppState>, session_id: String) -> Result<Value, String> {
    state.app.interrupt(&session_id).map_err(error)?;
    Ok(json!({ "ok": true }))
}

/// Toggles plan mode for the session's next turn (ADR-0004).
///
/// # Errors
/// Fails when the session is unknown.
#[tauri::command]
pub fn set_plan_mode(
    state: State<'_, AppState>,
    session_id: String,
    active: bool,
) -> Result<PlanModeResult, String> {
    state.app.set_plan_mode(&session_id, active).map_err(error)
}

/// Selects the model for the session's next turn.
///
/// # Errors
/// Fails when the session is unknown.
#[tauri::command]
pub fn set_model(
    state: State<'_, AppState>,
    session_id: String,
    model: String,
) -> Result<Value, String> {
    state.app.set_model(&session_id, &model).map_err(error)?;
    Ok(json!({ "ok": true }))
}

/// Saves per-Session options used by the next turn.
///
/// # Errors
/// Fails when the session is unknown or the session index cannot be written.
#[tauri::command]
pub fn set_run_options(
    state: State<'_, AppState>,
    session_id: String,
    fast_mode: bool,
    reasoning_effort: Option<ReasoningEffort>,
) -> Result<SessionView, String> {
    state
        .app
        .set_run_options(&session_id, fast_mode, reasoning_effort)
        .map_err(error)
}

/// Answers a pending `eht_question` tool call, unblocking the model.
///
/// # Errors
/// Fails when the request id is unknown or already answered.
#[tauri::command]
pub fn answer_question(
    state: State<'_, AppState>,
    request_id: String,
    answer: String,
) -> Result<Value, String> {
    state
        .app
        .answer_question(&request_id, &answer)
        .map_err(error)?;
    Ok(json!({ "ok": true }))
}

/// CONTEXT.md: Magic Words — hardcoded, not configurable. The composer
/// highlighter consumes the array in this order.
#[tauri::command]
#[must_use]
pub fn magic_words() -> Vec<String> {
    MAGIC_WORDS.iter().map(|word| (*word).to_string()).collect()
}

/// Current per-category visibility settings.
#[tauri::command]
#[must_use]
pub fn get_visibility(state: State<'_, AppState>) -> VisibilitySettings {
    state.app.visibility()
}

/// Sets one category's visibility mode.
#[tauri::command]
#[must_use]
pub fn set_visibility(
    state: State<'_, AppState>,
    category: VisibilityCategory,
    mode: VisibilityMode,
) -> Value {
    state.app.set_visibility(category, mode);
    json!({ "ok": true })
}
