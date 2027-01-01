//! 前端无关的会话应用服务。外层负责解析配置和装配具体适配器。
mod reconfigure;
pub use reconfigure::{ChangeKind, RuntimeServices};

pub mod settings;
pub use settings::{apply_policy_mode, apply_thinking};
pub mod approval;
pub mod auth;
pub mod branch;
pub mod changes;
pub mod credentials;
pub mod custom;
pub mod discovery;
pub mod error;
pub mod memory;
pub mod models;
pub mod paths;
pub mod permissions;
pub mod prompt;
pub mod reload;
pub mod review;
pub mod sandbox;
pub mod sessions;
pub mod skills;
pub mod trust;

pub use reload::{ContextRefreshReport, ReloadReport, StartupIssue};
pub use sessions::{history, resume};
pub mod session;
pub mod workspace;
pub use session::{AppSession, SessionHost};
