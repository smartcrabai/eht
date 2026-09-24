//! EHT's Tauri shell. It owns nothing but the window, the push-event channel
//! and the command registration; all behavior lives in the `eht` crate.

use std::sync::Arc;

use eht::app::{EhtApp, EventSink};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};

use crate::state::AppState;

pub mod commands;
pub mod state;

/// The single Tauri event every EHT push goes out on. The payload is always
/// `{"event": <name>, "payload": <value>}`, matching the previous push-frame
/// shape because `ui/app.js` switches on `event`.
pub const EVENT_CHANNEL: &str = "eht://event";

/// The command list, in one place: both `generate_handler!` and
/// [`COMMAND_NAMES`] are generated from it, so a renamed command cannot
/// silently diverge from the strings `ui/app.js` invokes.
macro_rules! eht_commands {
    ($expand:ident) => {
        $expand![
            list_providers,
            list_workspaces,
            pick_workspace,
            open_workspace,
            list_sessions,
            create_session,
            resume_session,
            stream_reconnected,
            send_prompt,
            interrupt,
            set_plan_mode,
            set_model,
            set_run_options,
            answer_question,
            magic_words,
            get_visibility,
            set_visibility,
        ]
    };
}

macro_rules! command_names {
    ($($name:ident),+ $(,)?) => { [$(stringify!($name)),+] };
}

macro_rules! command_handler {
    ($($name:ident),+ $(,)?) => { tauri::generate_handler![$(crate::commands::$name),+] };
}

/// Names of the commands registered with Tauri, exactly as the webview invokes
/// them.
pub const COMMAND_NAMES: [&str; 17] = eht_commands!(command_names);

/// Bridges `EhtApp`'s push events onto the webview.
struct TauriEventSink {
    handle: AppHandle,
}

impl EventSink for TauriEventSink {
    fn emit(&self, event: &str, payload: Value) {
        // A webview that is reloading or already gone must never abort a jcode
        // stream; `stream_reconnected()` replays what matters on reconnect.
        let _ = self
            .handle
            .emit(EVENT_CHANNEL, json!({ "event": event, "payload": payload }));
    }
}

/// Runs the desktop application. Blocks until the window closes; the event
/// loop may exit the process without returning, so `telemetry` is flushed on
/// `RunEvent::Exit`.
pub fn run(mut telemetry: eht::telemetry::Telemetry) {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let sink: Arc<dyn EventSink> = Arc::new(TauriEventSink {
                handle: app.handle().clone(),
            });
            // jcode Home setup, jcode executable/version checks, MCP registration, or
            // Tool Bridge failures surface here. Authentication state is shown in the
            // Provider picker instead of preventing startup.
            let eht = EhtApp::new(sink).map_err(|e| format!("EHT could not start: {e:#}"))?;
            app.manage(AppState { app: Arc::new(eht) });
            tracing::info!(version = env!("CARGO_PKG_VERSION"), "EHT started");
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, WindowEvent::CloseRequested { .. }) {
                // Kill live jcode process groups before the process exits so no
                // orphaned agent keeps writing into a workspace.
                if let Some(state) = window.try_state::<AppState>() {
                    state.app.shutdown();
                }
            }
        })
        .invoke_handler(eht_commands!(command_handler))
        .build(tauri::generate_context!());
    let app = match app {
        Ok(app) => app,
        Err(e) => {
            tracing::error!("EHT: {e}");
            telemetry.shutdown();
            std::process::exit(1);
        }
    };
    app.run(move |_, event| {
        if matches!(event, RunEvent::Exit) {
            telemetry.shutdown();
        }
    });
}
