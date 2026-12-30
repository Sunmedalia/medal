//! 自动补全浮窗（`/` 命令、参数与异步 `@file` 模糊索引）、交互选择器与审批面板。

mod autocomplete;
mod fuzzy;
mod indexer;
mod overlay_approval;
mod overlay_help;
mod overlay_picker;

#[cfg(test)]
mod tests;

use medal_core::RewindPoint;
use medal_protocol::SessionId;
use medal_provider::WireProtocol;

use crate::overlay_auth::AuthOverlayState;
use crate::overlay_doctor::DoctorOverlayState;
use crate::overlay_inspector::ToolInspectorOverlayState;
use crate::overlay_question::UserQuestionOverlayState;
use crate::overlay_settings::SettingsOverlayState;
use crate::overlay_statusbar::StatusBarOverlayState;
use crate::theme::ThemePalette;

pub use autocomplete::{AutocompleteKind, AutocompletePopup, CompletionItem};
pub use fuzzy::fuzzy_score;
pub use indexer::{FileIndex, spawn_workspace_indexer};
pub(crate) use overlay_approval::escape_untrusted_text;
pub use overlay_approval::{ApprovalOverlayState, PendingApproval};
pub use overlay_help::render_help_overlay;
use overlay_picker::picker_height;
pub use overlay_picker::{
    ModelPickerState, PickerState, QuickSelectItem, QuickSelectOverlayState, SessionPickerState,
    render_picker_box, render_picker_box_with_empty,
};

pub(crate) const MAX_POPUP_ROWS: usize = 8;

/// 斜杠命令参数补全种类（与 `medal-cli` 注册表一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCompleterKind {
    /// 无补全候选。
    None,
    /// 补全斜杠命令名（用于 `/help <cmd>`）。
    CommandName,
    /// 补全策略模式。
    PolicyMode,
    /// 补全推理思考深度。
    Effort,
    /// 补全模型 ID。
    ModelId,
    /// 补全会话 ID。
    SessionId,
    /// 补全 `/plan` 参数。
    PlanArg,
    /// 补全 `/permissions` 子动作。
    PermissionsAction,
    /// 补全 `/memory` 子动作。
    MemoryAction,
    /// 补全 `/review` 选项。
    ReviewFlag,
    /// 补全工作区相对路径。
    FilePath,
    /// 补全提供商 ID（用于 `/login` 与 `/logout`）。
    ProviderId,
    /// 补全 `/models` 子动作。
    ModelsAction,
    /// 补全 `/config` 子动作。
    ConfigAction,
    /// 补全 `/doctor` 子动作。
    DoctorAction,
    /// 补全 `/sessions` 子动作。
    SessionsAction,
    /// 补全 `/fullscreen` 子动作。
    FullscreenArg,
    /// 补全 `/statusbar` 预设与动作。
    StatusBarArg,
}

/// 斜杠命令元信息快照（供实时补全与 `/help` 展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandItem {
    /// 主命令名（不含 `/`）。
    pub name: String,
    /// 别名列表。
    pub aliases: Vec<String>,
    /// 所属分类标题。
    pub category: String,
    /// 参数签名提示。
    pub arg_hint: Option<String>,
    /// 单行描述。
    pub summary: String,
    /// 参数补全类型。
    pub completer: SlashCompleterKind,
}

/// 模型目录候选项（供 `Ctrl+P` / `/model` 选择器使用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelOption {
    /// 提供商标识。
    pub provider_id: String,
    /// 模型 ID。
    pub model_id: String,
    /// 展示名。
    pub display_name: String,
    /// 线协议。
    pub protocol: WireProtocol,
    /// 上下文窗口长度。
    pub context_window: u64,
    /// 最大输出长度。
    pub max_output_tokens: u64,
    /// 是否支持思考。
    pub supports_thinking: bool,
    /// 输入单价（$/1M tokens）。
    pub input_per_mtok: Option<f64>,
    /// 输出单价（$/1M tokens）。
    pub output_per_mtok: Option<f64>,
    /// 当前是否已有可用凭据（或免密本地网关）。
    pub auth_ready: bool,
    /// 凭据来源标签（如 `"auth.json"` / `"env"` / `"no key"`）。
    pub auth_tag: Option<String>,
}

/// 会话候选项（供 `/resume` 交互选择器使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOption {
    /// 会话 ID。
    pub id: SessionId,
    /// 最近使用的模型名。
    pub model: String,
    /// 人类可读标题。
    pub title: Option<String>,
    /// 绑定的工作区根目录。
    pub workspace_root: Option<String>,
    /// 事件条目数。
    pub entry_count: usize,
    /// 最近活跃时间戳（毫秒）。
    pub updated_at_ms: i64,
    /// 是否为当前正在运行的会话。
    pub is_current: bool,
}

/// 当前正在底部占位的交互式模态覆盖层。
#[derive(Debug, Clone)]
pub enum ActiveOverlay {
    /// 工具人工审批面板（含排队与拒绝理由输入）。
    Approval(ApprovalOverlayState),
    /// `ask_user` 交互式澄清提问面板（支持单选、多选与自由文本）。
    UserQuestion(UserQuestionOverlayState),
    /// 模型交互模糊选择器（`Ctrl+P` / `/model`）。
    ModelPicker(ModelPickerState),
    /// 会话恢复与管理选择器（`/resume`）。
    SessionPicker(SessionPickerState),
    /// 非破坏式 DAG 回退选择器（`Esc Esc` / `/rewind`）。
    RewindPicker(PickerState<RewindPoint>),
    /// API Key 与自定义网关交互配置浮窗（`/login`）。
    Auth(AuthOverlayState),
    /// 交互式配置编辑器浮窗（`/settings`）。
    Settings(SettingsOverlayState),
    /// 底部状态栏图形自定义浮窗（`/statusbar`）。
    StatusBar(Box<StatusBarOverlayState>),
    /// `/mode` 或 `/effort` 快速直选面板。
    QuickSelect(QuickSelectOverlayState),
    /// 环境健康诊断与一键修复浮窗（`/doctor`）。
    Doctor(DoctorOverlayState),
    /// Stage 2 双标签工具/详情检视抽屉（`Ctrl+O` 或点击 `[Inspect]` / `[Open Drawer]`）。
    ToolInspector(ToolInspectorOverlayState),
    /// 快捷键与斜杠命令速查卡（`/help`）。
    Help {
        /// 当前滚动行偏移。
        scroll: usize,
    },
}

impl ActiveOverlay {
    /// 返回覆盖层所需渲染高度。
    pub fn desired_height(&self, width: u16, max_height: u16, theme: &ThemePalette) -> u16 {
        match self {
            Self::Approval(app) => app.desired_height(width, max_height, theme),
            Self::UserQuestion(q) => q.desired_height(width, max_height),
            Self::ModelPicker(m) => picker_height(m.picker.filtered.len(), max_height),
            Self::SessionPicker(s) => picker_height(s.picker.filtered.len(), max_height),
            Self::RewindPicker(p) => picker_height(p.filtered.len(), max_height),
            Self::Auth(a) => a.desired_height(max_height),
            Self::Settings(s) => s.desired_height(max_height),
            Self::StatusBar(sb) => sb.desired_height(max_height),
            Self::QuickSelect(q) => {
                let rows = u16::try_from(q.items.len().clamp(1, MAX_POPUP_ROWS)).unwrap_or(6);
                rows.saturating_add(2).min(max_height.max(4))
            }
            Self::Doctor(d) => d.desired_height(max_height),
            Self::ToolInspector(insp) => insp.desired_height(max_height),
            Self::Help { .. } => max_height.clamp(8, 18),
        }
    }
}
