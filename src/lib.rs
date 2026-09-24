//! EHT core — every behavior the desktop shell exposes lives here.
//!
//! ADR-0010: `src-tauri` is a thin Tauri crate that only adapts these APIs to
//! `#[tauri::command]` handlers, so the orchestrator stays testable without a
//! webview. ADR-0011: the single Provider is jcode, driven as a
//! `jcode run --ndjson` subprocess.

pub mod app;
pub mod domain;
pub mod event;
pub mod jcode;
pub mod mcp_bridge;
pub mod plan_mode;
pub mod session;
pub mod telemetry;
pub mod tool_bridge;
pub mod tools;
pub mod types;
