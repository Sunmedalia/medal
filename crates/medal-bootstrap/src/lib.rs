//! Default adapters for in-process Medal clients. No terminal or argument parser required.
pub use medal_app::{auth, memory, skills, trust};
pub mod catalog_cache;
pub mod config;
pub mod error;
mod options;
pub mod prompt;
pub mod reviewer;
pub mod wiring;
pub use options::{LaunchOptions, SandboxMode};
pub mod accounts;
pub mod attachments;
pub mod branch;
pub mod client;
pub mod lifecycle;
pub mod reload;
pub mod resume;
pub mod settings;
pub mod workspace;
