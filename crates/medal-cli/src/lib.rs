//! `medal` CLI 组合根（Layer 4）：串联配置加载、`models.dev` 目录、项目记忆、运行时装配与终端交互。

pub use medal_app::auth;
pub use medal_bootstrap::catalog_cache;
mod changes;
pub mod cli;
pub mod clipboard;
pub mod commands;
pub mod config;
pub mod controller;
pub mod doctor;
pub mod editor;
pub use medal_bootstrap::error;
pub mod input;
pub use medal_app::memory;
mod models;
pub mod output;
pub use medal_bootstrap::prompt;
pub mod render;
pub mod repl;
mod resume;
pub use medal_bootstrap::reviewer;
pub mod sandbox_install;
pub use medal_app::skills;
mod startup;
mod subcommands;
pub use medal_app::trust;
pub mod tui_bridge;
pub mod tui_ops;
pub mod update;
pub use medal_bootstrap::wiring;

#[cfg(test)]
mod cli_entry_tests;

pub(crate) use resume::summarize_entry;
pub use startup::{run_cli, should_enable_interactive_tools, should_use_color};
