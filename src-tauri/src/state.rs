use std::sync::Arc;

use eht::app::EhtApp;

/// Managed Tauri state. Sessions, the jcode run registry, pending questions and
/// visibility settings all live inside `EhtApp`; this type intentionally holds
/// no second registry so the GUI and the `mcp-bridge` tool path observe exactly
/// the same runtime.
#[derive(Clone)]
pub struct AppState {
    /// The shared EHT orchestrator every command delegates to.
    pub app: Arc<EhtApp>,
}
