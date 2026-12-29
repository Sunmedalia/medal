//! `medal` 富终端 TUI 引擎（Layer 3.5）：Inline 原生滚动视口、`Ctrl+O` 全屏查看器与纯状态机组件库。
//!
//! # 架构定位
//! - 严禁反向依赖 `medal-cli`、`rustyline`、`clap` 或外设适配器 crate；
//! - 所有 UI 状态演进与渲染均可经由 [`TestSurface`] 零真实 TTY 确定性验证。

pub mod chrome;
pub mod composer;
pub mod diff;
pub mod error;
pub mod markdown;
pub mod overlay_auth;
pub mod overlay_doctor;
pub mod overlay_settings;
pub mod popup;
pub mod state;
pub mod terminal;
pub mod theme;
pub mod transcript;
pub mod widgets;
pub mod wrap;

pub use composer::ComposerState;
pub use error::TuiError;
pub use overlay_auth::{AuthOverlayState, AuthProbeStatus, AuthViewMode, ProviderAuthItem};
pub use overlay_doctor::{DoctorCheckItem, DoctorOverlayState, DoctorSeverity};
pub use overlay_settings::{SettingsOverlayState, SettingsSnapshot};
pub use popup::{
    ActiveOverlay, ModelOption, ModelPickerState, SessionOption, SessionPickerState,
    SlashCommandItem, SlashCompleterKind, spawn_workspace_indexer,
};
pub use state::{ScreenMode, TuiAction, TuiConfig, TuiEvent, TuiSessionInfo, TuiState};
pub use terminal::{CrosstermSurface, InlineTerminal, TerminalGuard, TerminalSurface, TestSurface};
pub use theme::ThemePalette;
pub use transcript::{AttachmentSummary, BannerInfo, TranscriptEntry, hydrate_from_entries};
pub use widgets::{desired_viewport_height, render_inline_viewport};
