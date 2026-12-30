//! `medal` 富终端 TUI 引擎（Layer 3.5）：Inline 原生滚动视口、全屏工作区与纯状态机组件库。
//!
//! # 架构定位
//! - 严禁反向依赖 `medal-cli`、`rustyline`、`clap` 或外设适配器 crate；
//! - 所有 UI 状态演进与渲染均可经由 [`TestSurface`] 零真实 TTY 确定性验证。

pub mod chrome;
pub mod clipboard;
pub mod composer;
pub mod diff;
pub mod error;
pub mod fullscreen;
pub mod markdown;
pub mod overlay_auth;
pub mod overlay_doctor;
pub mod overlay_inspector;
pub mod overlay_question;
pub mod overlay_settings;
pub mod overlay_statusbar;
pub mod popup;
pub mod state;
pub mod status_bar;
pub mod terminal;
pub mod theme;
pub mod transcript;
pub mod widgets;
pub mod wrap;

pub use clipboard::{ClipboardMethod, copy_to_clipboard, encode_osc52};
pub use composer::{ComposerState, SingleLineInput};
pub use error::TuiError;
pub use fullscreen::{
    FullscreenMouseOutcome, FullscreenState, TextPoint, TextSelection, render_fullscreen_workspace,
};
pub use markdown::{
    IncrementalMarkdownCache, MarkdownRenderOptions, render_markdown, render_markdown_with_options,
};
pub use overlay_auth::{AuthOverlayState, AuthProbeStatus, AuthViewMode, ProviderAuthItem};
pub use overlay_doctor::{DoctorCheckItem, DoctorOverlayState, DoctorSeverity};
pub use overlay_inspector::{InspectorTab, ToolInspectorOverlayState};
pub use overlay_question::{PendingUserQuestion, UserQuestionOverlayState};
pub use overlay_settings::{SettingsOverlayState, SettingsSnapshot};
pub use overlay_statusbar::StatusBarOverlayState;
pub use popup::{
    ActiveOverlay, AutocompleteKind, ModelOption, ModelPickerState, QuickSelectItem,
    QuickSelectOverlayState, SessionOption, SessionPickerState, SlashCommandItem,
    SlashCompleterKind, spawn_workspace_indexer,
};
pub use state::{
    ActiveToolState, ScreenMode, StreamingToolCallState, TuiAction, TuiConfig, TuiEvent,
    TuiSessionInfo, TuiState, TurnPhase,
};
pub use status_bar::{
    ContextChartStyle, EffortChartStyle, StatusBarConfig, StatusBarLayout, StatusBarPreset,
    StatusItemKind, TokenChartStyle,
};
pub use terminal::{CrosstermSurface, InlineTerminal, TerminalGuard, TerminalSurface, TestSurface};
pub use theme::{ThemeConfig, ThemePalette, ThemePreset};
pub use transcript::{
    AttachmentSummary, BannerInfo, EntryClickAction, ExpandConfig, InlineHitZone, ToolExpandLevel,
    TranscriptEntry, format_shell_command_lines, hydrate_from_entries,
};
pub use widgets::{desired_viewport_height, render_inline_viewport};
