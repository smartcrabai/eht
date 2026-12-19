//! EHT core — every behavior the desktop shell exposes lives here.
//!
//! The Tauri shell adapts the app APIs to commands and push events. Agent
//! sessions are driven through the jcode Rust SDK.

pub mod app;
pub mod config;
pub mod domain;
pub mod event;
pub mod jcode;
pub mod plan_mode;
pub mod session;
pub mod telemetry;
pub mod tools;
pub mod types;
