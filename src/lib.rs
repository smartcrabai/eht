//! EHT core — the app, its jcode SDK driver, and the terminal UI.
//!
//! The terminal UI (`tui`) drives the app APIs and renders push events. Agent
//! sessions are driven through the jcode Rust SDK.

pub mod app;
pub mod auth;
pub mod browser;
pub mod config;
pub mod dirs;
pub mod domain;
pub mod event;
pub mod hooks;
mod import;
mod input_queue;
pub mod jcode;
pub mod loop_run;
pub mod mcp;
pub mod models;
pub mod monitor;
pub mod plan_mode;
pub mod routing;
pub mod session;
pub mod skill_state;
pub mod skills;
pub mod spec_review;
pub mod subagent;
pub mod telemetry;
#[doc(hidden)]
pub mod testharness;
pub mod tools;
pub mod trust;
pub mod tui;
pub mod types;
pub mod workflow;
