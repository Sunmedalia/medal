//! Pure-Rust bare-GPUI native desktop client for Medal.
//!
//! This crate directly embeds [`medal_bootstrap::client::Client`] in-process with zero IPC,
//! zero third-party GPUI component libraries, `#![forbid(unsafe_code)]`, and no `medal-tui`
//! or `medal-cli` dependencies.

pub mod assets;
pub mod macos_notify;
pub mod runtime;
pub mod state;
pub mod theme;
pub mod ui;
