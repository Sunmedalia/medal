//! Application errors shared by frontends.
use thiserror::Error;
#[derive(Debug, Error)]
pub enum AppError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    State(#[from] medal_core::StateError),
    #[error("{0}")]
    Core(#[from] medal_core::CoreError),
    #[error("{0}")]
    Store(#[from] medal_core::StoreError),
}
