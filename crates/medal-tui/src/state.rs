//! 纯函数式 TUI 状态归约器：统一消费按键、粘贴、[`AgentEvent`] 与 [`TuiEvent`] 并输出确定性 [`TuiAction`]。

use std::collections::VecDeque;
use std::fmt;

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use medal_core::{ContextBreakdown, RewindPoint, ThinkingMode};
use medal_protocol::{
    AgentEvent, ApprovalDecision, EntryId, PolicyMode, SessionId, StopReason, TodoItem, TokenUsage,
    ToolCallId, TurnId, UserQuestionRequest, UserQuestionResponse,
};
use medal_provider::{ModelPricing, WireProtocol};
use serde_json::Value;

use crate::composer::{ComposerState, SingleLineInput};
use crate::fullscreen::{FullscreenExpandOutcome, FullscreenMouseOutcome, FullscreenState};
use crate::markdown::{MarkdownRenderOptions, MarkdownStreamCollector};
use crate::overlay_auth::{AuthOverlayState, AuthProbeStatus, ProviderAuthItem};
use crate::overlay_doctor::{DoctorCheckItem, DoctorOverlayState};
use crate::overlay_question::{PendingUserQuestion, UserQuestionOverlayState};
use crate::overlay_settings::{SettingsOverlayState, SettingsSnapshot};
use crate::overlay_statusbar::StatusBarOverlayState;
use crate::popup::{
    ActiveOverlay, ApprovalOverlayState, AutocompleteKind, AutocompletePopup, FileIndex,
    ModelOption, ModelPickerState, PendingApproval, PickerState, QuickSelectOverlayState,
    SessionOption, SessionPickerState, SlashCommandItem,
};
use crate::status_bar::StatusBarConfig;
use crate::theme::{ThemeConfig, ThemePalette};
use crate::transcript::{
    AttachmentSummary, BannerInfo, TranscriptEntry, TranscriptLog, format_tool_header,
    render_entry_compact_with_opts,
};
use crate::wrap::truncate_str_to_width;

const DOUBLE_CTRL_C_TICKS: u64 = 19; // ~1.5s (19 * 80ms)
const DOUBLE_ESC_TICKS: u64 = 8; // ~640ms
const MAX_HYDRATE_SCROLLBACK_ENTRIES: usize = 30;
const MAX_TOOL_PROGRESS_LINES: usize = 200;
const MAX_STREAMING_TOOL_ARGS_BYTES: usize = 64 * 1024;

/// 当前交互画面模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenMode {
    /// 主屏幕 Inline 原生滚动视口模式。
    #[default]
    Inline,
    /// `/fullscreen` 交互式全屏工作区模式（Alternate Screen + 可滚动对话区 + 底部停靠输入与状态栏）。
    Fullscreen,
}

/// 初始化 TUI 所需的静态环境配置。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TuiConfig {
    /// 版本号。
    pub version: String,
    /// 工作区展示名称（通常为目录基名）。
    pub workspace_name: String,
    /// 工作区完整路径文本。
    pub workspace_path: String,
    /// 是否启用了 OS 沙箱。
    pub sandbox_enabled: bool,
    /// 是否为 `--sandbox read-only` 强制只读模式。
    pub read_only: bool,
    /// 是否允许 ANSI 彩色输出。
    pub use_color: bool,
    /// 是否启动即进入 `/fullscreen` 交互式全屏工作区。
    pub initial_fullscreen: bool,
    /// 全屏模式下是否启用鼠标滚轮滚动。
    pub mouse_scroll: bool,
    /// 是否在代码块左侧展示行号。
    pub markdown_line_numbers: bool,
    /// 底部自定义状态栏配置。
    pub status_bar: StatusBarConfig,
    /// 已加载记忆文件数。
    pub memory_count: usize,
    /// 内建斜杠命令数。
    pub builtin_command_count: usize,
    /// 自定义 Markdown 命令数。
    pub custom_command_count: usize,
}

/// 运行期会动态变化的会话状态快照。
#[derive(Debug, Clone)]
pub struct TuiSessionInfo {
    /// 当前会话 ID。
    pub session_id: SessionId,
    /// 当前模型 ID。
    pub model_id: String,
    /// 当前提供商标识。
    pub provider_id: String,
    /// 当前凭据或网关是否已就绪。
    pub provider_ready: bool,
    /// 当前凭据脱敏状态描述（如 `auth.json (sk-ant…)` 或 `missing`）。
    pub api_key_status: String,
    /// 线协议类型。
    pub protocol: WireProtocol,
    /// 思考模式。
    pub thinking: ThinkingMode,
    /// 推理深度文本（如有）。
    pub effort: Option<String>,
    /// 策略模式。
    pub policy_mode: PolicyMode,
    /// 上下文窗口占比 (`0..=100`)。
    pub context_utilization_percent: u8,
    /// 估算当前上下文已占用 Token 数。
    pub context_estimated_tokens: u64,
    /// 当前模型上下文窗口总容量。
    pub context_window: u64,
    /// 累计会话 Token 统计。
    pub cumulative_usage: TokenUsage,
    /// 按当前模型单价估算的累计美元费用。
    pub estimated_cost_usd: Option<f64>,
    /// 可选定价元数据。
    pub pricing: Option<ModelPricing>,
    /// 当前 Git 分支名。
    pub git_branch: Option<String>,
}

/// 模型正在流式生成参数的工具调用状态（由 `AgentEvent::ModelToolCallDelta` 驱动）。
#[derive(Debug, Clone)]
pub struct StreamingToolCallState {
    /// 工具调用 ID。
    pub call_id: String,
    /// 工具名称。
    pub tool_name: String,
    /// 增量累积的原始 JSON 入参缓冲（受控上限 64KB）。
    pub args_buf: String,
    /// 已接收的累计参数字节数。
    pub args_bytes: usize,
    /// 首个增量到达时刻的逻辑时钟毫秒数。
    pub started_ms: u64,
    /// 从半成品 JSON 中增量提取的关键字段摘要（如 `path` / `command` / `pattern`）。
    pub preview_hint: Option<String>,
    /// `preview_hint` 对应的 JSON 字符串值是否已见到闭合引号（未闭合前持续增量刷新）。
    preview_finalized: bool,
}

impl StreamingToolCallState {
    /// 构造新的流式工具调用参数收集状态。
    pub fn new(call_id: String, tool_name: String, started_ms: u64) -> Self {
        Self {
            call_id,
            tool_name,
            args_buf: String::new(),
            args_bytes: 0,
            started_ms,
            preview_hint: None,
            preview_finalized: false,
        }
    }

    /// 追加新的 JSON 入参片段并增量提取可读目标摘要。
    pub fn append_args(&mut self, delta: &str) {
        self.args_bytes = self.args_bytes.saturating_add(delta.len());
        if self.args_buf.len() < MAX_STREAMING_TOOL_ARGS_BYTES {
            let room = MAX_STREAMING_TOOL_ARGS_BYTES - self.args_buf.len();
            if delta.len() <= room {
                self.args_buf.push_str(delta);
            } else {
                let mut end = room;
                while end > 0 && !delta.is_char_boundary(end) {
                    end -= 1;
                }
                self.args_buf.push_str(&delta[..end]);
            }
        }
        if !self.preview_finalized
            && let Some((hint, closed)) =
                extract_tool_call_preview_hint(&self.tool_name, &self.args_buf)
        {
            self.preview_hint = Some(hint);
            self.preview_finalized = closed;
        }
    }

    /// 格式化为人类可读的流式工具准备标题（如 `Edit(src/lib.rs)` 或 `Bash(cargo test…)`）。
    pub fn display_header(&self) -> String {
        let verb = match self.tool_name.as_str() {
            "read_file" => "Read",
            "list_dir" => "List",
            "edit_file" => "Edit",
            "multi_edit" => "MultiEdit",
            "write_file" => "Write",
            "glob" => "Glob",
            "grep" => "Grep",
            "shell_exec" => "Bash",
            "shell_bg_start" => "BgStart",
            "shell_bg_poll" => "BgPoll",
            "shell_bg_stop" => "BgStop",
            "todo_write" => "Todo",
            "ask_user" => "Ask",
            "spawn_subagent" => "Subagent",
            other if !other.is_empty() => other,
            _ => "tool",
        };
        match &self.preview_hint {
            Some(hint) => format!("{verb}({})", truncate_str_to_width(hint, 48)),
            None => verb.to_owned(),
        }
    }
}

/// 活跃 Turn 的细粒度实时阶段（用于状态条精准呈现当前瓶颈与进展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnPhase {
    /// 空闲态。
    Idle,
    /// 已发送请求，等待模型首个流式字节（TTFT）。
    Connecting,
    /// 正在接收模型推理/思考流。
    Thinking,
    /// 正在接收模型 Markdown 正文流。
    Streaming,
    /// 模型正在流式拼装工具调用 JSON 参数。
    PreparingTool,
    /// 正在执行一个或多个工具。
    RunningTools,
}

/// 运行中正在执行的单次工具状态。
#[derive(Debug, Clone)]
pub struct ActiveToolState {
    /// 工具调用 ID。
    pub call_id: String,
    /// 工具名。
    pub tool_name: String,
    /// 格式化后的一句话工具头。
    pub header: String,
    /// 精简入参 JSON。
    pub input: Option<Value>,
    /// 开始时刻的动画 Tick。
    pub started_tick: u64,
    /// 开始时刻的逻辑时钟毫秒数。
    pub started_ms: u64,
    /// 最新一条进度消息（向后兼容快速读取）。
    pub progress: Option<String>,
    /// 实时进度多行环形缓冲（最多保留 200 行）。
    pub progress_lines: VecDeque<String>,
    /// 本工具累计收到的进度行数。
    pub total_progress_lines: usize,
}

/// 单轮 Turn 进行中的流式收集状态。
#[derive(Debug, Default)]
pub struct TurnRuntimeState {
    /// 活跃 Turn ID（空闲时为 `None`）。
    pub turn_id: Option<TurnId>,
    /// 本轮启动时刻的动画 Tick。
    pub started_tick: u64,
    /// 本轮启动时刻的逻辑时钟毫秒数。
    pub started_ms: u64,
    /// 未提交的思考增量缓冲。
    pub thinking_buf: String,
    /// 思考开始时刻的 Tick。
    pub thinking_started_tick: Option<u64>,
    /// 思考开始时刻的逻辑时钟毫秒数。
    pub thinking_started_ms: Option<u64>,
    /// 增量 Markdown 收集器。
    pub markdown: MarkdownStreamCollector,
    /// 本轮累计收到的文本增量字节数。
    pub text_bytes: usize,
    /// 本轮累计收到的思考增量字节数。
    pub thinking_bytes: usize,
    /// 正在流式生成参数的工具调用列表。
    pub streaming_tool_calls: Vec<StreamingToolCallState>,
    /// 当前并发执行中的工具列表。
    pub active_tools: Vec<ActiveToolState>,
}

impl TurnRuntimeState {
    /// 推导当前活跃 Turn 所处的细粒度运行阶段。
    pub fn phase(&self, turn_pending: bool) -> TurnPhase {
        if self.turn_id.is_none() && !turn_pending {
            return TurnPhase::Idle;
        }
        if !self.active_tools.is_empty() {
            return TurnPhase::RunningTools;
        }
        if !self.streaming_tool_calls.is_empty() {
            return TurnPhase::PreparingTool;
        }
        if !self.markdown.full_markdown().is_empty() {
            return TurnPhase::Streaming;
        }
        if !self.thinking_buf.is_empty() {
            return TurnPhase::Thinking;
        }
        TurnPhase::Connecting
    }
}

/// 由桥接层送入 [`TuiState`] 的应用级异步事件。
#[derive(Debug, Clone)]
pub enum TuiEvent {
    /// 普通通知或错误提示。
    Notice {
        /// 提示内容。
        text: String,
        /// 是否为错误级别。
        is_error: bool,
    },
    /// 斜杠命令产生的结构化多行报告或 Diff。
    CommandReport {
        /// 报告标题。
        title: String,
        /// 报告正文。
        body: String,
        /// 是否以 Unified Diff 着色渲染。
        is_diff: bool,
    },
    /// 上下文预算拆解报告（来自 `/context`）。
    ContextBreakdown(ContextBreakdown),
    /// 会话与模型元信息更新。
    SessionUpdated(TuiSessionInfo),
    /// `/new` 或 `/resume` 切换会话后重置本地 Transcript 并重放新会话历史。
    ResetSession {
        /// 新会话摘要信息。
        session: Box<TuiSessionInfo>,
        /// 新会话欢迎横幅。
        banner: Box<BannerInfo>,
        /// 若恢复历史会话则附带重放条目。
        history: Vec<TranscriptEntry>,
    },
    /// 恢复/切换会话后批量重放历史条目。
    HydrateHistory(Vec<TranscriptEntry>),
    /// 同步分叉或回退后的权威活跃分支历史（原地更新查看器，不重复刷入 Scrollback）。
    SyncTranscript(Vec<TranscriptEntry>),
    /// 后台工作区 `@file` 索引就绪。
    FileIndexReady(Vec<String>),
    /// 模型列表刷新。
    ModelCatalogUpdated(Vec<ModelOption>),
    /// 打开交互式模型选择器。
    OpenModelPicker,
    /// 打开交互式会话选择器。
    OpenSessionPicker(Vec<SessionOption>),
    /// 打开交互式 DAG 回退选择器。
    OpenRewindPicker(Vec<RewindPoint>),
    /// 打开帮助速查卡。
    OpenHelp,
    /// 标记手动 `/compact` 开始。
    CompactionStarted,
    /// 标记用户提示词已准备好提交（携带已展开的 `@path` 附件摘要）。
    PromptPrepared {
        /// 原始用户输入文本。
        text: String,
        /// 附着的文件/目录摘要列表。
        attachments: Vec<AttachmentSummary>,
    },
    /// 本地 `!shell` 命令执行完毕回执。
    LocalShellFinished {
        /// 执行的命令串。
        command: String,
        /// 进程退出码（被中断为 `None`）。
        exit_code: Option<i32>,
        /// 附加提示。
        notice: Option<String>,
    },
    /// Git 分支刷新。
    GitBranchUpdated(Option<String>),
    /// 定价元数据更新。
    PricingUpdated(Option<ModelPricing>),
    /// 更新可用提供商 ID 补全列表。
    ProviderListUpdated(Vec<String>),
    /// 在 Transcript 中展示引导卡片（如缺少 API Key 或启动配置异常）。
    ShowSetupCard {
        /// 引导标题。
        title: String,
        /// `(标签, 说明)` 列表。
        items: Vec<(String, String)>,
        /// 底部提示语。
        hint: String,
    },
    /// 打开 `/login` 凭据配置浮窗。
    OpenAuthOverlay {
        /// 提供商凭据状态列表。
        providers: Vec<ProviderAuthItem>,
        /// 可选预先展开的提供商 ID。
        focus_provider: Option<String>,
    },
    /// 刷新已打开的 `/login` 浮窗内容与连通性探测状态。
    AuthOverlayUpdated {
        /// 最新提供商列表。
        providers: Vec<ProviderAuthItem>,
        /// 最新探测结果。
        probe_status: Option<AuthProbeStatus>,
        /// 底部反馈消息。
        notice: Option<String>,
    },
    /// 打开 `/settings` 配置编辑器浮窗。
    OpenSettingsOverlay(SettingsSnapshot),
    /// 刷新已打开的 `/settings` 浮窗内容。
    SettingsUpdated {
        /// 最新设置快照。
        snapshot: SettingsSnapshot,
        /// 保存回执 `(消息, 是否错误)`。
        status_msg: Option<(String, bool)>,
    },
    /// 打开 `/doctor` 诊断与修复浮窗。
    OpenDoctorOverlay(Vec<DoctorCheckItem>),
    /// 刷新已打开的 `/doctor` 浮窗内容。
    DoctorUpdated {
        /// 最新诊断列表。
        checks: Vec<DoctorCheckItem>,
        /// 修复结果提示 `(消息, 是否错误)`。
        status_msg: Option<(String, bool)>,
    },
    /// 设置或清除后台异步任务指示器（如 `Syncing models.dev...`）。
    BackgroundActivity(Option<String>),
    /// 打开 `/statusbar` 交互式状态栏自定义浮窗。
    OpenStatusBarOverlay,
    /// 打开通用快速单选浮窗（如 `/mode`、`/effort` 无参数模式）。
    OpenQuickSelect(QuickSelectOverlayState),
    /// 应用并同步更新底部状态栏配置。
    StatusBarConfigUpdated(Box<StatusBarConfig>),
    /// 持久化底部状态栏配置回执（成功同步或失败回滚与错误提示）。
    StatusBarUpdated {
        /// 最新生效的底部状态栏配置。
        config: Box<StatusBarConfig>,
        /// 底部反馈消息 `(消息, 是否错误)`。
        status_msg: Option<(String, bool)>,
    },
    /// 更新 Markdown 代码块行号开关。
    MarkdownLineNumbersUpdated(bool),
    /// 更新全屏鼠标滚轮滚动开关。
    MouseScrollUpdated(bool),
    /// 同步会话活跃分支的任务清单（用于恢复或分叉回退后对齐视图）。
    TodosUpdated(Vec<TodoItem>),
    /// 更新活跃后台 Shell 任务数及可选状态栏摘要。
    BackgroundJobsUpdated {
        /// 当前活跃后台任务数。
        count: usize,
        /// 可选自定义摘要文本。
        summary: Option<String>,
    },
    /// 动态切换终端语义配色主题配置。
    ThemeUpdated(ThemeConfig),
}

/// [`TuiState`] 归约后交由桥接层执行的副作用动作。
#[derive(Clone, PartialEq, Eq)]
pub enum TuiAction {
    /// 提交新的一轮用户对话提示词。
    SubmitPrompt(String),
    /// 执行斜杠命令。
    ExecuteSlash {
        /// 命令名（不含前导 `/`）。
        name: String,
        /// 原始参数串。
        args: String,
    },
    /// 挂起 TUI 运行本地 `!shell` 命令。
    RunLocalShell(String),
    /// Turn 运行中注入 `Steer` 纠偏引导。
    Steer(String),
    /// 中断当前 Turn 或压缩任务。
    Cancel,
    /// 回复挂起的工具人工审批请求。
    ApprovalResponse {
        /// 匹配的调用 ID。
        call_id: ToolCallId,
        /// 审批决议。
        decision: ApprovalDecision,
        /// 是否同步切换为 `AutoEdit` 模式。
        switch_to_auto_edit: bool,
    },
    /// 回复挂起的 `ask_user` 用户提问请求。
    AnswerUserQuestion {
        /// 匹配的调用 ID。
        call_id: ToolCallId,
        /// 用户的选择或自定义文本答复。
        response: UserQuestionResponse,
    },
    /// 运行中切换权限策略模式。
    SetPolicyMode(PolicyMode),
    /// 从模型选择器切换模型。
    SwitchModel(String),
    /// 从会话选择器切换历史会话。
    SwitchSession(SessionId),
    /// 从回退选择器执行无损分叉。
    ForkToEntry(EntryId),
    /// 切换进入 `/fullscreen` 交互式全屏工作区。
    EnterFullscreen {
        /// 是否同步启用鼠标滚轮捕获。
        mouse_capture: bool,
    },
    /// 退出 `/fullscreen` 返回 Inline 滚动视口。
    LeaveFullscreen,
    /// 动态切换终端鼠标捕获开关。
    SetMouseCapture(bool),
    /// 将文本复制到系统与终端剪贴板。
    CopyToClipboard(String),
    /// 清屏重绘。
    RedrawScreen,
    /// 保存提供商 API Key 或自定义网关到 `~/.medal/auth.json` 并热重载。
    SaveProviderAuth {
        /// 提供商标识。
        provider_id: String,
        /// API Key（修改网关或本地免密时可为 `None`）。
        api_key: Option<String>,
        /// 可选 Base URL 覆盖。
        base_url: Option<String>,
        /// 可选线协议（自定义网关）。
        protocol: Option<WireProtocol>,
        /// 可选默认模型 ID。
        default_model: Option<String>,
        /// 是否为新增自定义兼容网关。
        is_custom: bool,
    },
    /// 移除已保存的提供商凭据。
    RemoveProviderAuth {
        /// 目标提供商标识。
        provider_id: String,
    },
    /// 发起远端端点连通性与 `/models` 发现探测。
    TestProviderConnection {
        /// 提供商标识。
        provider_id: String,
        /// 可选表单内尚未保存的临时 API Key。
        api_key: Option<String>,
        /// 目标 Base URL。
        base_url: String,
        /// 线协议。
        protocol: WireProtocol,
    },
    /// 修改单条设置项并持久化到当前配置文件。
    UpdateSetting {
        /// 设置键名。
        key: String,
        /// 序列化后的设置值。
        value: String,
    },
    /// 从磁盘重新加载全局配置、凭据、记忆与自定义命令。
    ReloadConfigFromDisk,
    /// 执行 `/doctor` 中单条关联修复动作。
    RunDoctorRepair {
        /// 稳定修复动作 ID。
        repair_id: String,
    },
    /// 一键执行 `/doctor` 中全部安全自动修复动作。
    RunDoctorRepairAll,
    /// 重新扫描环境诊断状态。
    RefreshDoctor,
    /// 后台异步同步 `models.dev` 目录缓存。
    SyncModelsCatalog,
    /// 从模型选择器或配置跳转至 `/login`。
    OpenAuthForProvider(Option<String>),
    /// 打开 `/settings` 面板。
    OpenSettings,
    /// 打开 `/statusbar` 状态栏定制面板。
    OpenStatusBar,
    /// 持久化并同步底部状态栏配置。
    SaveStatusBarConfig(Box<StatusBarConfig>),
    /// 打开 `/doctor` 面板。
    OpenDoctor,
    /// 删除选中的持久化历史会话。
    DeleteSession(SessionId),
    /// 重命名指定历史会话。
    RenameSession {
        /// 目标会话 ID。
        session_id: SessionId,
        /// 新标题。
        title: String,
    },
    /// 将指定历史会话导出为 Markdown。
    ExportSession(SessionId),
    /// 挂起 TUI 并调用 `$VISUAL`/`$EDITOR` 编辑复杂提示词（`Ctrl+G` 触发）。
    OpenExternalEditor {
        /// 编辑器初始草稿文本。
        initial_text: String,
    },
    /// 优雅退出交互会话。
    Quit,
}

impl fmt::Debug for TuiAction {
    #[allow(clippy::too_many_lines)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SubmitPrompt(s) => f.debug_tuple("SubmitPrompt").field(s).finish(),
            Self::ExecuteSlash { name, args } => f
                .debug_struct("ExecuteSlash")
                .field("name", name)
                .field("args", args)
                .finish(),
            Self::RunLocalShell(cmd) => f.debug_tuple("RunLocalShell").field(cmd).finish(),
            Self::Steer(s) => f.debug_tuple("Steer").field(s).finish(),
            Self::Cancel => f.write_str("Cancel"),
            Self::ApprovalResponse {
                call_id,
                decision,
                switch_to_auto_edit,
            } => f
                .debug_struct("ApprovalResponse")
                .field("call_id", call_id)
                .field("decision", decision)
                .field("switch_to_auto_edit", switch_to_auto_edit)
                .finish(),
            Self::AnswerUserQuestion { call_id, response } => f
                .debug_struct("AnswerUserQuestion")
                .field("call_id", call_id)
                .field("response", response)
                .finish(),
            Self::SetPolicyMode(mode) => f.debug_tuple("SetPolicyMode").field(mode).finish(),
            Self::SwitchModel(m) => f.debug_tuple("SwitchModel").field(m).finish(),
            Self::SwitchSession(sid) => f.debug_tuple("SwitchSession").field(sid).finish(),
            Self::ForkToEntry(eid) => f.debug_tuple("ForkToEntry").field(eid).finish(),
            Self::EnterFullscreen { mouse_capture } => f
                .debug_struct("EnterFullscreen")
                .field("mouse_capture", mouse_capture)
                .finish(),
            Self::LeaveFullscreen => f.write_str("LeaveFullscreen"),
            Self::SetMouseCapture(enabled) => {
                f.debug_tuple("SetMouseCapture").field(enabled).finish()
            }
            Self::CopyToClipboard(text) => f
                .debug_struct("CopyToClipboard")
                .field("text_len", &text.len())
                .finish(),
            Self::RedrawScreen => f.write_str("RedrawScreen"),
            Self::SaveProviderAuth {
                provider_id,
                api_key,
                base_url,
                protocol,
                default_model,
                is_custom,
            } => f
                .debug_struct("SaveProviderAuth")
                .field("provider_id", provider_id)
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .field("base_url", base_url)
                .field("protocol", protocol)
                .field("default_model", default_model)
                .field("is_custom", is_custom)
                .finish(),
            Self::RemoveProviderAuth { provider_id } => f
                .debug_struct("RemoveProviderAuth")
                .field("provider_id", provider_id)
                .finish(),
            Self::TestProviderConnection {
                provider_id,
                api_key,
                base_url,
                protocol,
            } => f
                .debug_struct("TestProviderConnection")
                .field("provider_id", provider_id)
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .field("base_url", base_url)
                .field("protocol", protocol)
                .finish(),
            Self::UpdateSetting { key, value } => f
                .debug_struct("UpdateSetting")
                .field("key", key)
                .field("value", value)
                .finish(),
            Self::ReloadConfigFromDisk => f.write_str("ReloadConfigFromDisk"),
            Self::RunDoctorRepair { repair_id } => f
                .debug_struct("RunDoctorRepair")
                .field("repair_id", repair_id)
                .finish(),
            Self::RunDoctorRepairAll => f.write_str("RunDoctorRepairAll"),
            Self::RefreshDoctor => f.write_str("RefreshDoctor"),
            Self::SyncModelsCatalog => f.write_str("SyncModelsCatalog"),
            Self::OpenAuthForProvider(p) => f.debug_tuple("OpenAuthForProvider").field(p).finish(),
            Self::OpenSettings => f.write_str("OpenSettings"),
            Self::OpenStatusBar => f.write_str("OpenStatusBar"),
            Self::SaveStatusBarConfig(cfg) => {
                f.debug_tuple("SaveStatusBarConfig").field(cfg).finish()
            }
            Self::OpenDoctor => f.write_str("OpenDoctor"),
            Self::DeleteSession(sid) => f.debug_tuple("DeleteSession").field(sid).finish(),
            Self::RenameSession { session_id, title } => f
                .debug_struct("RenameSession")
                .field("session_id", session_id)
                .field("title", title)
                .finish(),
            Self::ExportSession(sid) => f.debug_tuple("ExportSession").field(sid).finish(),
            Self::OpenExternalEditor { initial_text } => f
                .debug_struct("OpenExternalEditor")
                .field("initial_text", initial_text)
                .finish(),
            Self::Quit => f.write_str("Quit"),
        }
    }
}

/// `medal-tui` 核心纯函数状态机。
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct TuiState {
    /// 静态环境配置。
    pub config: TuiConfig,
    /// 实时会话信息。
    pub session: TuiSessionInfo,
    /// 自适应语义配色主题。
    pub theme: ThemePalette,
    /// 可用斜杠命令列表。
    pub commands: Vec<SlashCommandItem>,
    /// 可用模型目录列表。
    pub models: Vec<ModelOption>,
    /// 可用提供商 ID 列表（供 `/login` 与 `/logout` 补全）。
    pub providers: Vec<String>,
    /// 已知会话列表缓存（供 `/resume` 补全）。
    pub sessions: Vec<SessionOption>,
    /// 工作区 `@file` 模糊索引。
    pub files: FileIndex,
    /// 完整会话结构化日志。
    pub transcript: TranscriptLog,
    /// 多行输入编辑器。
    pub composer: ComposerState,
    /// 输入区上方自动补全浮窗。
    pub autocomplete: AutocompletePopup,
    /// 底部模态覆盖层（审批、选择器、帮助）。
    pub overlay: Option<ActiveOverlay>,
    /// `/fullscreen` 交互式全屏工作区状态。
    pub fullscreen: FullscreenState,
    /// 当前画面模式（Inline 或 `/fullscreen` 全屏工作区）。
    pub screen_mode: ScreenMode,
    /// 自定义底部状态栏配置。
    pub status_bar: StatusBarConfig,
    /// 是否在代码块左侧展示行号。
    pub markdown_line_numbers: bool,
    /// 全屏模式下是否启用鼠标滚轮滚动。
    pub mouse_scroll_enabled: bool,
    /// 等待刷入原生 Scrollback 的渲染行队列。
    pending_scrollback: Vec<ratatui::text::Line<'static>>,
    /// 批处理期间延迟刷新流式 Markdown 的目标列宽（在批末或 `take_pending_scrollback` 时单次提交）。
    pending_md_flush_width: Option<u16>,
    #[cfg(test)]
    md_scrollback_flush_count: usize,
    /// 活跃 Turn 运行状态。
    pub turn: TurnRuntimeState,
    /// 已提交至运行时但尚未收到 `TurnStarted` 的并发占位标记。
    pub turn_pending: bool,
    /// 是否正在执行手动上下文压缩。
    pub compacting: bool,
    /// 压缩开始时刻 Tick。
    pub compacting_started_tick: u64,
    /// 后台非阻塞操作提示（如 `Syncing models.dev catalog...`）。
    pub bg_activity: Option<String>,
    /// 当前活跃后台 Shell 任务数（供状态栏展示）。
    pub bg_job_count: usize,
    /// 可选后台 Shell 摘要文本（优先于 `bg_job_count` 在状态栏展示）。
    pub bg_jobs_summary: Option<String>,
    /// 当前活跃分支上的结构化任务清单（由 `todo_write` 维护，驱动实时任务条）。
    pub todos: Vec<TodoItem>,
    /// 本轮已发出的运行中 Steer 次数。
    pub steer_sent_count: usize,
    /// `Alt+Enter` 排队的 Follow-up 提示词队列。
    pub follow_up_queue: VecDeque<String>,
    /// 是否实时预览思考过程（`Ctrl+T` 切换）。
    pub show_live_thinking: bool,
    /// 全局 80ms 动画时钟计数。
    pub tick_count: u64,
    /// 累计逻辑墙钟毫秒数（用于精确不漂移的实时耗时显示）。
    pub elapsed_ms: u64,
    clock_rem_ms: u64,
    ctrl_c_arm_until_tick: Option<u64>,
    esc_arm_until_tick: Option<u64>,
    copy_toast: Option<(String, u64)>,
}

impl TuiState {
    /// 构造初始 TUI 状态并按终端实际宽度生成欢迎横幅。
    pub fn new(
        config: TuiConfig,
        session: TuiSessionInfo,
        commands: Vec<SlashCommandItem>,
        models: Vec<ModelOption>,
        initial_width: u16,
    ) -> Self {
        let theme = ThemePalette::adaptive(config.use_color);
        let screen_mode = if config.initial_fullscreen {
            ScreenMode::Fullscreen
        } else {
            ScreenMode::Inline
        };
        let status_bar = config.status_bar.clone();
        let markdown_line_numbers = config.markdown_line_numbers;
        let mouse_scroll_enabled = config.mouse_scroll;
        let mut state = Self {
            config: config.clone(),
            session: session.clone(),
            theme,
            commands,
            models,
            providers: Vec::new(),
            sessions: Vec::new(),
            files: FileIndex::default(),
            transcript: TranscriptLog::new(),
            composer: ComposerState::new(),
            autocomplete: AutocompletePopup::default(),
            overlay: None,
            fullscreen: FullscreenState::default(),
            screen_mode,
            status_bar,
            markdown_line_numbers,
            mouse_scroll_enabled,
            pending_scrollback: Vec::new(),
            pending_md_flush_width: None,
            #[cfg(test)]
            md_scrollback_flush_count: 0,
            turn: TurnRuntimeState::default(),
            turn_pending: false,
            compacting: false,
            compacting_started_tick: 0,
            bg_activity: None,
            bg_job_count: 0,
            bg_jobs_summary: None,
            todos: Vec::new(),
            steer_sent_count: 0,
            follow_up_queue: VecDeque::new(),
            show_live_thinking: false,
            tick_count: 0,
            elapsed_ms: 0,
            clock_rem_ms: 0,
            ctrl_c_arm_until_tick: None,
            esc_arm_until_tick: None,
            copy_toast: None,
        };
        let banner = BannerInfo {
            version: config.version,
            model_id: session.model_id,
            provider_id: session.provider_id,
            api_key_status: session.api_key_status,
            provider_ready: session.provider_ready,
            protocol: session.protocol,
            thinking: session.thinking,
            effort: session.effort,
            policy_mode: session.policy_mode,
            sandbox_enabled: config.sandbox_enabled,
            workspace: config.workspace_path,
            git_branch: session.git_branch,
            session_id: session.session_id,
            memory_count: config.memory_count,
            builtin_command_count: config.builtin_command_count,
            custom_command_count: config.custom_command_count,
        };
        state.push_transcript_and_scrollback(TranscriptEntry::Banner(banner), initial_width);
        state
    }

    /// 是否有活跃 Turn 正在运行或已提交等待启动。
    pub const fn is_busy(&self) -> bool {
        self.turn.turn_id.is_some() || self.turn_pending
    }

    /// 返回当前 Markdown 渲染开关配置。
    pub const fn md_opts(&self) -> MarkdownRenderOptions {
        MarkdownRenderOptions {
            show_line_numbers: self.markdown_line_numbers,
        }
    }

    pub(crate) const fn emits_inline_scrollback(&self) -> bool {
        matches!(self.screen_mode, ScreenMode::Inline)
    }

    /// 是否处于 `/fullscreen` 交互式全屏工作区模式。
    pub const fn is_fullscreen(&self) -> bool {
        matches!(self.screen_mode, ScreenMode::Fullscreen)
    }

    /// 是否处于全屏 Alternate Screen 模式。
    pub const fn is_alt_screen(&self) -> bool {
        matches!(self.screen_mode, ScreenMode::Fullscreen)
    }

    /// 从 Inline 切换进入 `/fullscreen` 交互式全屏工作区。
    pub fn enter_fullscreen(&mut self) -> Vec<TuiAction> {
        if self.is_fullscreen() {
            return Vec::new();
        }
        self.pending_md_flush_width = None;
        if self.pending_scrollback.is_empty() {
            self.fullscreen.inline_synced_entries = self.transcript.entries().len();
        } else {
            self.fullscreen.inline_synced_entries = self
                .fullscreen
                .inline_synced_entries
                .min(self.transcript.entries().len());
            self.pending_scrollback.clear();
        }
        self.screen_mode = ScreenMode::Fullscreen;
        self.fullscreen.follow_tail = true;
        vec![TuiAction::EnterFullscreen {
            mouse_capture: self.mouse_scroll_enabled,
        }]
    }

    /// 从 `/fullscreen` 退回 Inline 滚动模式，并增量补刷未写入终端 Scrollback 的历史条目。
    pub fn leave_fullscreen(&mut self, width: u16) -> Vec<TuiAction> {
        if !self.is_fullscreen() {
            return Vec::new();
        }
        let md_opts = self.md_opts();
        let entries = self.transcript.entries();
        let synced = self.fullscreen.inline_synced_entries.min(entries.len());
        let unsynced = &entries[synced..];
        let skip = unsynced
            .len()
            .saturating_sub(MAX_HYDRATE_SCROLLBACK_ENTRIES);
        if skip > 0 {
            self.pending_scrollback
                .extend(render_entry_compact_with_opts(
                    &TranscriptEntry::Notice {
                        text: format!("exited fullscreen ({skip} earlier entries omitted)"),
                        is_error: false,
                    },
                    width,
                    &self.theme,
                    false,
                    md_opts,
                ));
        }
        for entry in unsynced.iter().skip(skip) {
            self.pending_scrollback
                .extend(render_entry_compact_with_opts(
                    entry,
                    width,
                    &self.theme,
                    self.show_live_thinking,
                    md_opts,
                ));
        }
        self.pending_md_flush_width = None;
        if !self.turn.markdown.full_markdown().is_empty() {
            let committed =
                self.turn
                    .markdown
                    .take_committed_lines_with_opts(width, &self.theme, md_opts);
            self.pending_scrollback.extend(committed);
        }
        self.fullscreen.clear_selection();
        self.fullscreen.inline_synced_entries = entries.len();
        self.screen_mode = ScreenMode::Inline;
        vec![TuiAction::LeaveFullscreen]
    }

    /// 设置活跃后台 Shell 任务数量与可选状态栏摘要。
    pub fn set_bg_jobs(&mut self, count: usize, summary: Option<String>) {
        self.bg_job_count = count;
        self.bg_jobs_summary = summary;
    }

    /// 按 [`ThemeConfig`] 动态切换配色调色板并失效所有渲染缓存。
    pub fn set_theme_config(&mut self, cfg: &ThemeConfig) {
        self.theme = ThemePalette::from_config(cfg, self.config.use_color);
        self.fullscreen.invalidate_cache();
    }

    /// 标记新提示词已发出等待运行时启动 Turn，并锚定本轮起始墙钟防止闪现陈旧耗时。
    pub fn mark_turn_pending(&mut self) {
        self.turn_pending = true;
        self.turn.started_ms = self.elapsed_ms;
    }

    /// 处理鼠标事件（滚轮与点击展开），触发重绘时返回 `true`。
    pub fn handle_mouse(&mut self, mouse: MouseEvent, width: u16, height: u16) -> bool {
        self.handle_mouse_with_actions(mouse, width, height).0
    }

    /// 处理鼠标事件并返回 `(是否需要重绘, 触发的 TuiAction 列表)`。
    pub fn handle_mouse_with_actions(
        &mut self,
        mouse: MouseEvent,
        width: u16,
        _height: u16,
    ) -> (bool, Vec<TuiAction>) {
        // 1. 模态浮窗：仅在 /fullscreen 且开启鼠标捕获时响应滚轮，审批浮窗额外支持选项点击（Inline 视口坐标为相对坐标）
        if self.overlay.is_some() {
            if self.is_fullscreen() && self.mouse_scroll_enabled {
                if matches!(self.overlay, Some(ActiveOverlay::Approval(_))) {
                    return self.handle_approval_mouse(mouse, width);
                }
                return self.handle_overlay_mouse_scroll(mouse);
            }
            return (false, Vec::new());
        }

        if !self.is_fullscreen() || self.overlay.is_some() || !self.mouse_scroll_enabled {
            return (false, Vec::new());
        }

        match self
            .fullscreen
            .handle_mouse(mouse, &self.transcript, &self.theme, self.elapsed_ms)
        {
            FullscreenMouseOutcome::None => (false, Vec::new()),
            FullscreenMouseOutcome::Redraw => (true, Vec::new()),
            FullscreenMouseOutcome::ToggleLiveThinking => {
                self.show_live_thinking = !self.show_live_thinking;
                (true, Vec::new())
            }
            FullscreenMouseOutcome::Copied(text) => (true, self.trigger_copy(text)),
        }
    }

    fn handle_approval_mouse(&mut self, mouse: MouseEvent, width: u16) -> (bool, Vec<TuiAction>) {
        let Some(ActiveOverlay::Approval(app)) = self.overlay.take() else {
            return (false, Vec::new());
        };
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                let changed = app.scroll_preview(-3);
                self.overlay = Some(ActiveOverlay::Approval(app));
                (changed, Vec::new())
            }
            MouseEventKind::ScrollDown => {
                let changed = app.scroll_preview(3);
                self.overlay = Some(ActiveOverlay::Approval(app));
                (changed, Vec::new())
            }
            MouseEventKind::Down(MouseButton::Left) if !app.editing_reason => {
                if let Some(choice_idx) = app.hit_test_option(mouse.column, mouse.row) {
                    let hotkeys_locked = self.tick_count < app.hotkeys_armed_after_tick;
                    if hotkeys_locked && choice_idx != 3 {
                        self.overlay = Some(ActiveOverlay::Approval(app));
                        return (false, Vec::new());
                    }
                    let acts = self.apply_approval_choice(app, choice_idx, width);
                    return (true, acts);
                }
                self.overlay = Some(ActiveOverlay::Approval(app));
                (false, Vec::new())
            }
            _ => {
                self.overlay = Some(ActiveOverlay::Approval(app));
                (false, Vec::new())
            }
        }
    }

    fn handle_overlay_mouse_scroll(&mut self, mouse: MouseEvent) -> (bool, Vec<TuiAction>) {
        let up = match mouse.kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            _ => return (false, Vec::new()),
        };
        let Some(overlay) = &mut self.overlay else {
            return (false, Vec::new());
        };
        let changed = match overlay {
            ActiveOverlay::ModelPicker(mp) => {
                if up {
                    mp.picker.select_prev();
                } else {
                    mp.picker.select_next();
                }
                !mp.picker.filtered.is_empty()
            }
            ActiveOverlay::SessionPicker(sp) => {
                if up {
                    sp.picker.select_prev();
                } else {
                    sp.picker.select_next();
                }
                !sp.picker.filtered.is_empty()
            }
            ActiveOverlay::RewindPicker(p) => {
                if up {
                    p.select_prev();
                } else {
                    p.select_next();
                }
                !p.filtered.is_empty()
            }
            ActiveOverlay::Auth(auth) => auth.handle_mouse_scroll(up),
            ActiveOverlay::Settings(settings) => settings.handle_mouse_scroll(up),
            ActiveOverlay::StatusBar(sb) => sb.handle_mouse_scroll(up),
            ActiveOverlay::Doctor(doctor) => doctor.handle_mouse_scroll(up),
            ActiveOverlay::QuickSelect(q) => q.handle_mouse_scroll(up),
            ActiveOverlay::UserQuestion(q) => q.handle_mouse_scroll(up),
            ActiveOverlay::Help { scroll } => {
                let prev = *scroll;
                if up {
                    *scroll = scroll.saturating_sub(3);
                } else {
                    *scroll = scroll.saturating_add(3);
                }
                *scroll != prev
            }
            ActiveOverlay::Approval(_) => false,
        };
        (changed, Vec::new())
    }

    /// 是否需要后台 80ms 动画时钟（空闲时返回 `false`，保证零 CPU 占用）。
    pub const fn needs_animation_tick(&self) -> bool {
        self.is_busy()
            || self.compacting
            || self.bg_activity.is_some()
            || matches!(&self.overlay, Some(ActiveOverlay::Auth(a)) if a.is_probing())
            || self.ctrl_c_arm_until_tick.is_some()
            || self.esc_arm_until_tick.is_some()
            || self.copy_toast.is_some()
    }

    /// 返回当前尚未过期的剪贴板复制提示文本（供输入区顶部边框显示）。
    pub fn active_copy_notice(&self) -> Option<&str> {
        self.copy_toast
            .as_ref()
            .filter(|(_, until)| self.tick_count <= *until)
            .map(|(msg, _)| msg.as_str())
    }

    pub(crate) fn trigger_copy(&mut self, text: String) -> Vec<TuiAction> {
        let line_count = text.lines().count().max(1);
        let label = if text.contains('\n') {
            if line_count == 1 {
                "Copied 1 line".to_owned()
            } else {
                format!("Copied {line_count} lines")
            }
        } else {
            format!("Copied {} chars", text.chars().count())
        };
        self.copy_toast = Some((label, self.tick_count.saturating_add(25)));
        vec![TuiAction::CopyToClipboard(text)]
    }

    fn open_overlay(&mut self, overlay: ActiveOverlay) {
        self.fullscreen.clear_selection();
        self.overlay = Some(overlay);
    }

    /// 是否正处于双击 `Ctrl+C` 退出确认窗口内。
    pub fn ctrl_c_armed(&self) -> bool {
        self.ctrl_c_arm_until_tick
            .is_some_and(|until| self.tick_count <= until)
    }

    /// 是否正处于双击 `Esc` 回退确认窗口内。
    pub fn esc_armed(&self) -> bool {
        self.esc_arm_until_tick
            .is_some_and(|until| self.tick_count <= until)
    }

    /// 推进一帧确定性 80ms 动画时钟并清理过期双击提示状态。
    pub fn tick(&mut self) {
        self.elapsed_ms = self.elapsed_ms.saturating_add(80);
        self.advance_tick_frame();
    }

    /// 按真实墙钟差值（毫秒）推进时钟并按 80ms 周期 O(1) 步进动画帧；跨过至少一帧时返回 `true`。
    pub fn advance_clock(&mut self, delta_ms: u64) -> bool {
        if delta_ms == 0 {
            return false;
        }
        self.elapsed_ms = self.elapsed_ms.saturating_add(delta_ms);
        self.clock_rem_ms = self.clock_rem_ms.saturating_add(delta_ms);
        let steps = self.clock_rem_ms / 80;
        self.clock_rem_ms %= 80;
        if steps == 0 {
            return false;
        }
        self.tick_count = self.tick_count.saturating_add(steps);
        self.expire_armed_shortcuts();
        true
    }

    fn advance_tick_frame(&mut self) {
        self.tick_count = self.tick_count.saturating_add(1);
        self.expire_armed_shortcuts();
    }

    fn expire_armed_shortcuts(&mut self) {
        if self
            .ctrl_c_arm_until_tick
            .is_some_and(|until| self.tick_count > until)
        {
            self.ctrl_c_arm_until_tick = None;
        }
        if self
            .esc_arm_until_tick
            .is_some_and(|until| self.tick_count > until)
        {
            self.esc_arm_until_tick = None;
        }
        if self
            .copy_toast
            .as_ref()
            .is_some_and(|(_, until)| self.tick_count > *until)
        {
            self.copy_toast = None;
        }
    }

    /// 将批处理期间延迟累积的已定型 Markdown 行一次性刷入待写入 Scrollback 队列。
    pub fn flush_streaming_markdown_scrollback(&mut self, width: u16) {
        self.pending_md_flush_width = None;
        if !self.emits_inline_scrollback() || self.turn.markdown.full_markdown().is_empty() {
            return;
        }
        let opts = self.md_opts();
        let committed = self
            .turn
            .markdown
            .take_committed_lines_with_opts(width, &self.theme, opts);
        #[cfg(test)]
        {
            self.md_scrollback_flush_count = self.md_scrollback_flush_count.saturating_add(1);
        }
        self.pending_scrollback.extend(committed);
    }

    /// 取出全部待写入原生 Scrollback 的渲染行（自动执行一次延迟流式 Markdown 批末刷新）。
    pub fn take_pending_scrollback(&mut self) -> Vec<ratatui::text::Line<'static>> {
        if let Some(width) = self.pending_md_flush_width.take() {
            self.flush_streaming_markdown_scrollback(width);
        }
        if self.emits_inline_scrollback() {
            self.fullscreen.inline_synced_entries = self.transcript.entries().len();
        }
        std::mem::take(&mut self.pending_scrollback)
    }

    /// 返回当前斜杠命令的内联灰字参数提示。
    pub fn inline_slash_hint(&self) -> Option<String> {
        let trimmed = self.composer.text().trim_start();
        let after = trimmed.strip_prefix('/')?;
        if after.contains('\n') {
            return None;
        }
        if !after.contains(char::is_whitespace) {
            let key = after.to_ascii_lowercase();
            let cmd = self
                .commands
                .iter()
                .find(|c| c.name == key || c.aliases.iter().any(|a| a == &key))?;
            return Some(match &cmd.arg_hint {
                Some(h) => format!(" {h} — {}", cmd.summary),
                None => format!(" — {}", cmd.summary),
            });
        }
        let (name, rest) = after.split_once(char::is_whitespace)?;
        if !rest.trim().is_empty() {
            return None;
        }
        let key = name.to_ascii_lowercase();
        let cmd = self
            .commands
            .iter()
            .find(|c| c.name == key || c.aliases.iter().any(|a| a == &key))?;
        cmd.arg_hint.clone()
    }

    /// 处理 Bracketed Paste 事件。
    pub fn handle_paste(&mut self, raw: &str) {
        if let Some(overlay) = &mut self.overlay {
            handle_overlay_paste(overlay, raw, &self.config.workspace_path);
            return;
        }
        self.fullscreen.clear_selection();
        self.composer.handle_paste(raw);
        self.refresh_autocomplete();
    }

    /// 处理终端按键事件并产出待执行的 [`TuiAction`] 列表。
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        terminal_width: u16,
        _terminal_height: u16,
    ) -> Vec<TuiAction> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        if let Some(global) = self.handle_global_shortcut(key, terminal_width) {
            return global;
        }
        if self.overlay.is_some() {
            let actions = self.handle_overlay_key(key, terminal_width);
            if (self.is_busy() || self.compacting) && actions.iter().any(requires_idle_runtime) {
                let msg = "Wait for the current task to finish before applying changes";
                match &mut self.overlay {
                    Some(ActiveOverlay::Auth(auth)) => {
                        auth.status_notice = Some(msg.to_owned());
                        auth.probe_status = AuthProbeStatus::Err(msg.to_owned());
                    }
                    Some(ActiveOverlay::Settings(settings)) => {
                        settings.status_msg = Some((msg.to_owned(), true));
                    }
                    Some(ActiveOverlay::Doctor(doctor)) => {
                        doctor.status_msg = Some((msg.to_owned(), true));
                    }
                    _ => self.push_notice(msg, true, terminal_width),
                }
                return Vec::new();
            }
            return actions;
        }
        if self.composer.is_reverse_searching() {
            self.composer.handle_reverse_search_key(key);
            self.refresh_autocomplete();
            return Vec::new();
        }
        self.handle_composer_key(key, terminal_width)
    }

    fn handle_global_shortcut(&mut self, key: KeyEvent, width: u16) -> Option<Vec<TuiAction>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.is_fullscreen()
            && self.overlay.is_none()
            && matches!(key.code, KeyCode::Char('c' | 'C'))
            && ((ctrl && (shift || key.code == KeyCode::Char('C')))
                || key.modifiers.contains(KeyModifiers::SUPER)
                || (key.modifiers.contains(KeyModifiers::ALT) && !ctrl))
        {
            if let Some(text) = self.fullscreen.extract_selected_text(&self.theme) {
                self.fullscreen.clear_selection();
                return Some(self.trigger_copy(text));
            }
            if let Some(reply) = self
                .transcript
                .entries()
                .iter()
                .rev()
                .find_map(|e| match e {
                    TranscriptEntry::AssistantMarkdown { markdown } if !markdown.is_empty() => {
                        Some(markdown.clone())
                    }
                    _ => None,
                })
            {
                self.copy_toast = Some((
                    "Copied last reply".to_owned(),
                    self.tick_count.saturating_add(25),
                ));
                return Some(vec![TuiAction::CopyToClipboard(reply)]);
            }
            return Some(Vec::new());
        }
        if ctrl && key.code == KeyCode::Char('t') {
            self.fullscreen.clear_selection();
            self.show_live_thinking = !self.show_live_thinking;
            let state_word = if self.show_live_thinking {
                "expanded"
            } else {
                "collapsed"
            };
            self.push_notice(format!("thinking preview {state_word}"), false, width);
            return Some(Vec::new());
        }
        if key.code == KeyCode::BackTab || (key.code == KeyCode::Tab && shift) {
            return Some(self.handle_cycle_policy_mode(width));
        }
        if ctrl && key.code == KeyCode::Char('l') {
            return Some(vec![TuiAction::RedrawScreen]);
        }
        None
    }

    #[allow(clippy::too_many_lines)]
    fn handle_composer_key(&mut self, key: KeyEvent, width: u16) -> Vec<TuiAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if ctrl && key.code == KeyCode::Char('c') {
            return self.handle_ctrl_c();
        }
        if ctrl && key.code == KeyCode::Char('d') && !self.is_busy() && self.composer.is_empty() {
            return vec![TuiAction::Quit];
        }
        if ctrl && key.code == KeyCode::Char('p') && !self.is_busy() && !self.compacting {
            self.open_model_picker();
            return Vec::new();
        }
        if ctrl && key.code == KeyCode::Char('r') {
            self.fullscreen.clear_selection();
            self.composer.start_reverse_search();
            self.autocomplete.clear();
            return Vec::new();
        }
        if ctrl && key.code == KeyCode::Char('g') {
            return vec![TuiAction::OpenExternalEditor {
                initial_text: self.composer.expanded_text(),
            }];
        }
        if ctrl && key.code == KeyCode::Char('y') {
            if let Some(reply) = self.last_assistant_reply() {
                self.copy_toast = Some((
                    "Copied last reply".to_owned(),
                    self.tick_count.saturating_add(25),
                ));
                return vec![TuiAction::CopyToClipboard(reply)];
            }
            self.push_notice("no assistant reply to copy", false, width);
            return Vec::new();
        }
        self.ctrl_c_arm_until_tick = None;

        if key.code == KeyCode::Esc {
            return self.handle_esc_key();
        }
        self.esc_arm_until_tick = None;

        if self.autocomplete.visible {
            match key.code {
                KeyCode::Up => {
                    self.autocomplete.select_prev();
                    self.autocomplete.navigated = true;
                    return Vec::new();
                }
                KeyCode::Down => {
                    self.autocomplete.select_next();
                    self.autocomplete.navigated = true;
                    return Vec::new();
                }
                KeyCode::Tab => {
                    self.accept_autocomplete();
                    return Vec::new();
                }
                KeyCode::Enter if !shift && !alt => {
                    if let Some(acts) = self.handle_autocomplete_enter(width) {
                        return acts;
                    }
                }
                _ => {}
            }
        }
        if self.is_fullscreen() {
            match key.code {
                KeyCode::PageUp => {
                    self.fullscreen.page_up();
                    return Vec::new();
                }
                KeyCode::PageDown => {
                    self.fullscreen.page_down();
                    return Vec::new();
                }
                KeyCode::Up if alt && !ctrl => {
                    self.fullscreen.scroll_up(1);
                    return Vec::new();
                }
                KeyCode::Down if alt && !ctrl => {
                    self.fullscreen.scroll_down(1);
                    return Vec::new();
                }
                KeyCode::Home if alt && !ctrl => {
                    self.fullscreen.jump_top();
                    return Vec::new();
                }
                KeyCode::End if alt && !ctrl => {
                    self.fullscreen.jump_bottom();
                    return Vec::new();
                }
                KeyCode::Char('e' | 'E') if alt && !ctrl => {
                    if self.fullscreen.toggle_visible_expandable(&self.transcript)
                        == FullscreenExpandOutcome::ToggleLiveThinking
                    {
                        self.show_live_thinking = !self.show_live_thinking;
                    }
                    return Vec::new();
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Enter {
            return self.handle_enter_key(alt, shift, width);
        }

        let inner_w = ComposerState::inner_width_for(width);
        if self.composer.handle_edit_key(key, inner_w) {
            self.fullscreen.clear_selection();
            self.refresh_autocomplete();
        }
        Vec::new()
    }

    fn handle_autocomplete_enter(&mut self, width: u16) -> Option<Vec<TuiAction>> {
        let (start, end) = self.autocomplete.replace_range;
        let text = self.composer.text();
        match self.autocomplete.kind {
            AutocompleteKind::SlashCommand => {
                if !self.autocomplete.navigated {
                    if end < text.len() {
                        return Some(self.submit_composer_input(width));
                    }
                    let trimmed = text.trim();
                    if let Some(after) = trimmed.strip_prefix('/')
                        && !after.contains(char::is_whitespace)
                    {
                        let needle = after.to_ascii_lowercase();
                        let exact = self
                            .commands
                            .iter()
                            .any(|c| c.name == needle || c.aliases.iter().any(|a| a == &needle));
                        if exact {
                            return Some(self.submit_composer_input(width));
                        }
                    }
                }
                let item = self.autocomplete.current().cloned()?;
                self.accept_autocomplete();
                if item.append_space {
                    Some(Vec::new())
                } else {
                    Some(self.submit_composer_input(width))
                }
            }
            AutocompleteKind::SlashArg => {
                if !self.autocomplete.navigated
                    || text.get(start..end).is_none()
                    || end < text.len()
                {
                    return Some(self.submit_composer_input(width));
                }
                let item = self.autocomplete.current().cloned()?;
                self.accept_autocomplete();
                if item.continues_input {
                    Some(Vec::new())
                } else {
                    Some(self.submit_composer_input(width))
                }
            }
            AutocompleteKind::AtFile => {
                if self.autocomplete.navigated {
                    self.accept_autocomplete();
                    Some(Vec::new())
                } else {
                    None
                }
            }
            AutocompleteKind::None => None,
        }
    }

    fn handle_ctrl_c(&mut self) -> Vec<TuiAction> {
        self.esc_arm_until_tick = None;
        if self.is_fullscreen()
            && !self.is_busy()
            && !self.compacting
            && let Some(text) = self.fullscreen.extract_selected_text(&self.theme)
        {
            self.fullscreen.clear_selection();
            self.ctrl_c_arm_until_tick = None;
            return self.trigger_copy(text);
        }
        if self.is_busy() || self.compacting {
            self.ctrl_c_arm_until_tick = None;
            return vec![TuiAction::Cancel];
        }
        if !self.composer.is_empty() {
            self.composer.clear();
            self.autocomplete.clear();
            self.ctrl_c_arm_until_tick = None;
            return Vec::new();
        }
        if self.ctrl_c_armed() {
            return vec![TuiAction::Quit];
        }
        self.ctrl_c_arm_until_tick = Some(self.tick_count.saturating_add(DOUBLE_CTRL_C_TICKS));
        Vec::new()
    }

    fn handle_esc_key(&mut self) -> Vec<TuiAction> {
        if self.autocomplete.visible {
            self.autocomplete.clear();
            return Vec::new();
        }
        if self.is_fullscreen()
            && !self.is_busy()
            && !self.compacting
            && self.fullscreen.clear_selection()
        {
            self.esc_arm_until_tick = None;
            return Vec::new();
        }
        if self.is_busy() || self.compacting {
            self.esc_arm_until_tick = None;
            return vec![TuiAction::Cancel];
        }
        if self.composer.is_empty() {
            if self.esc_armed() {
                self.esc_arm_until_tick = None;
                return vec![TuiAction::ExecuteSlash {
                    name: "rewind".to_owned(),
                    args: String::new(),
                }];
            }
            self.esc_arm_until_tick = Some(self.tick_count.saturating_add(DOUBLE_ESC_TICKS));
        }
        Vec::new()
    }

    fn handle_enter_key(&mut self, alt: bool, shift: bool, width: u16) -> Vec<TuiAction> {
        if self.composer.has_odd_trailing_backslashes_at_cursor() && !shift && !alt {
            self.composer.backspace();
            self.composer.insert_newline();
            self.refresh_autocomplete();
            return Vec::new();
        }
        if self.composer.text().trim_start().starts_with('/') {
            if shift || (alt && !self.is_busy()) {
                self.composer.insert_newline();
                self.refresh_autocomplete();
                return Vec::new();
            }
            return self.submit_composer_input(width);
        }
        if alt && self.is_busy() {
            let queued = self.composer.take_submission();
            self.autocomplete.clear();
            if !queued.is_empty() {
                self.fullscreen.clear_selection();
                self.composer.push_history(&queued);
                self.follow_up_queue.push_back(queued);
            }
            return Vec::new();
        }
        if shift || alt {
            self.composer.insert_newline();
            self.refresh_autocomplete();
            return Vec::new();
        }
        self.submit_composer_input(width)
    }

    /// 批量消费一组 [`AgentEvent`] 并在批末单次刷新流式 Markdown（避免逐 delta 高频重扫）。
    pub fn apply_agent_batch(
        &mut self,
        events: impl IntoIterator<Item = AgentEvent>,
        width: u16,
    ) -> Vec<TuiAction> {
        let mut actions = Vec::new();
        for event in events {
            actions.extend(self.apply_agent_event(event, width));
        }
        if let Some(flush_w) = self.pending_md_flush_width.take() {
            self.flush_streaming_markdown_scrollback(flush_w);
        }
        actions
    }

    /// 消费来自运行时的 [`AgentEvent`]，推进流式展示并按需产出后续 [`TuiAction`]。
    pub fn apply_agent_event(&mut self, event: AgentEvent, width: u16) -> Vec<TuiAction> {
        let mut actions = Vec::new();
        match event {
            AgentEvent::TurnStarted { turn_id } => {
                self.turn_pending = false;
                self.pending_md_flush_width = None;
                self.fullscreen.live_tools_expanded = false;
                self.fullscreen.invalidate_streaming_cache();
                self.turn = TurnRuntimeState {
                    turn_id: Some(turn_id),
                    started_tick: self.tick_count,
                    started_ms: self.elapsed_ms,
                    ..TurnRuntimeState::default()
                };
            }
            AgentEvent::ModelThinkingDelta { delta, .. } => {
                if self.turn.thinking_started_tick.is_none() {
                    self.turn.thinking_started_tick = Some(self.tick_count);
                    self.turn.thinking_started_ms = Some(self.elapsed_ms);
                }
                self.turn.thinking_bytes = self.turn.thinking_bytes.saturating_add(delta.len());
                self.turn.thinking_buf.push_str(&delta);
            }
            AgentEvent::ModelTextDelta { delta, .. } => {
                self.flush_pending_thinking(width);
                self.turn.text_bytes = self.turn.text_bytes.saturating_add(delta.len());
                self.turn.markdown.push_delta(&delta);
                if self.emits_inline_scrollback() {
                    // 延迟到批末或取帧（take_pending_scrollback）时单次刷新，避免每帧最多 128 次重复扫描
                    self.pending_md_flush_width = Some(width);
                }
            }
            AgentEvent::ModelToolCallDelta {
                call_id,
                name,
                args_delta,
                ..
            } => self.on_model_tool_call_delta(&call_id, name, &args_delta, width),
            AgentEvent::ToolStarted {
                call_id,
                tool_name,
                input,
                ..
            } => self.on_tool_started(&call_id, tool_name, input, width),
            AgentEvent::ToolProgress {
                call_id, message, ..
            } => self.on_tool_progress(&call_id, &message),
            AgentEvent::ToolFinished {
                call_id,
                tool_name,
                is_error,
                output_preview,
                output,
                ..
            } => {
                self.on_tool_finished(&call_id, tool_name, is_error, output_preview, output, width);
            }
            AgentEvent::ApprovalRequested {
                turn_id,
                call_id,
                tool_name,
                input,
                capability,
                reason,
            } => self.on_approval_requested(
                turn_id, call_id, tool_name, input, capability, reason, width,
            ),
            AgentEvent::UserQuestionRequested {
                turn_id,
                call_id,
                request,
            } => self.on_user_question_requested(turn_id, call_id, request, width),
            AgentEvent::TodoListUpdated { items } => {
                self.todos = items;
            }
            AgentEvent::TurnCompleted {
                usage, stop_reason, ..
            } => self.on_turn_completed(usage, stop_reason, width, &mut actions),
            other => self.apply_control_or_error_event(other, width),
        }
        actions
    }

    fn on_model_tool_call_delta(
        &mut self,
        call_id: &ToolCallId,
        name: Option<String>,
        args_delta: &str,
        width: u16,
    ) {
        self.flush_pending_thinking(width);
        let cid = call_id.to_string();
        if let Some(existing) = self
            .turn
            .streaming_tool_calls
            .iter_mut()
            .find(|c| c.call_id == cid)
        {
            if existing.tool_name.is_empty()
                && let Some(n) = name
            {
                existing.tool_name = n;
            }
            if !args_delta.is_empty() {
                existing.append_args(args_delta);
            }
            return;
        }
        let mut st = StreamingToolCallState {
            call_id: cid,
            tool_name: name.unwrap_or_default(),
            args_buf: String::new(),
            args_bytes: 0,
            started_ms: self.elapsed_ms,
            preview_hint: None,
            preview_finalized: false,
        };
        if !args_delta.is_empty() {
            st.append_args(args_delta);
        }
        self.turn.streaming_tool_calls.push(st);
    }

    fn on_tool_started(
        &mut self,
        call_id: &ToolCallId,
        tool_name: String,
        input: Option<Value>,
        width: u16,
    ) {
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        let header = format_tool_header(&tool_name, input.as_ref());
        self.turn.active_tools.push(ActiveToolState {
            call_id: cid,
            tool_name,
            header,
            input,
            started_tick: self.tick_count,
            started_ms: self.elapsed_ms,
            progress: None,
            progress_lines: VecDeque::new(),
            total_progress_lines: 0,
        });
    }

    fn on_tool_progress(&mut self, call_id: &ToolCallId, message: &str) {
        let cid = call_id.to_string();
        let Some(tool) = self.turn.active_tools.iter_mut().find(|t| t.call_id == cid) else {
            return;
        };
        let mut latest = None;
        for raw_line in message.lines() {
            let trimmed = raw_line.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            if tool.progress_lines.len() >= MAX_TOOL_PROGRESS_LINES {
                tool.progress_lines.pop_front();
            }
            tool.progress_lines.push_back(trimmed.to_owned());
            tool.total_progress_lines = tool.total_progress_lines.saturating_add(1);
            latest = Some(trimmed.to_owned());
        }
        if let Some(last) = latest {
            tool.progress = Some(last);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dispatches queued tool approval request"
    )]
    fn on_approval_requested(
        &mut self,
        turn_id: TurnId,
        call_id: ToolCallId,
        tool_name: String,
        input: Value,
        capability: medal_protocol::CapabilityKind,
        reason: String,
        width: u16,
    ) {
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        let req = PendingApproval {
            turn_id,
            call_id,
            tool_name,
            input,
            capability,
            reason,
        };
        if let Some(ActiveOverlay::Approval(app)) = &mut self.overlay {
            app.push(req);
        } else {
            let interrupted_overlay = self.overlay.is_some();
            let mut app = ApprovalOverlayState::default();
            if interrupted_overlay {
                app.selected = 3;
                app.hotkeys_armed_after_tick = self.tick_count.saturating_add(4);
            }
            app.push(req);
            self.open_overlay(ActiveOverlay::Approval(app));
            if interrupted_overlay {
                self.push_notice(
                    "approval requested (interrupted active overlay; press Esc/n or wait briefly to confirm)",
                    false,
                    width,
                );
            }
        }
    }

    fn on_user_question_requested(
        &mut self,
        turn_id: TurnId,
        call_id: ToolCallId,
        request: UserQuestionRequest,
        width: u16,
    ) {
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        let pending = PendingUserQuestion {
            turn_id,
            call_id,
            request,
        };
        if let Some(ActiveOverlay::UserQuestion(q)) = &mut self.overlay {
            q.push(pending);
        } else {
            let mut q = UserQuestionOverlayState::default();
            q.push(pending);
            self.open_overlay(ActiveOverlay::UserQuestion(q));
        }
    }

    fn on_tool_finished(
        &mut self,
        call_id: &ToolCallId,
        tool_name: String,
        is_error: bool,
        output_preview: String,
        output: Option<String>,
        width: u16,
    ) {
        // 拒绝/拦截/非法入参/未知工具可能跳过 ToolStarted 直达 ToolFinished：此处兜底落盘并清掉流式准备态
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        let cid = call_id.to_string();
        self.turn.streaming_tool_calls.retain(|c| c.call_id != cid);
        let removed = self
            .turn
            .active_tools
            .iter()
            .position(|t| t.call_id == cid)
            .map(|idx| self.turn.active_tools.remove(idx));
        let (header, input, duration_ms) = match removed {
            Some(t) => (
                t.header,
                t.input,
                self.elapsed_ms.saturating_sub(t.started_ms),
            ),
            None => (format_tool_header(&tool_name, None), None, 0),
        };
        self.push_transcript_and_scrollback(
            TranscriptEntry::ToolExecution {
                call_id: cid,
                tool_name,
                header_summary: header,
                input,
                output_preview,
                full_output: output,
                is_error,
                duration_ms,
            },
            width,
        );
    }

    fn on_turn_completed(
        &mut self,
        usage: TokenUsage,
        stop_reason: StopReason,
        width: u16,
        actions: &mut Vec<TuiAction>,
    ) {
        self.flush_pending_thinking(width);
        self.flush_pending_markdown(width);
        let duration_ms = self.elapsed_ms.saturating_sub(self.turn.started_ms);
        self.turn_pending = false;
        self.turn.turn_id = None;
        self.turn.streaming_tool_calls.clear();
        self.turn.active_tools.clear();
        self.steer_sent_count = 0;
        if matches!(
            self.overlay,
            Some(ActiveOverlay::Approval(_) | ActiveOverlay::UserQuestion(_))
        ) {
            self.overlay = None;
        }

        self.session.cumulative_usage.accumulate(&usage);
        let cost = self.session.pricing.map(|p| p.estimate_cost_usd(usage));
        if let Some(p) = self.session.pricing {
            self.session.estimated_cost_usd =
                Some(p.estimate_cost_usd(self.session.cumulative_usage));
        }

        self.push_transcript_and_scrollback(
            TranscriptEntry::TurnSummary {
                stop_reason,
                usage,
                duration_ms,
                estimated_cost_usd: cost,
            },
            width,
        );

        if matches!(
            stop_reason,
            StopReason::Cancelled | StopReason::Failed | StopReason::MaxSteps
        ) {
            self.follow_up_queue.clear();
        } else if let Some(next_prompt) = self.follow_up_queue.pop_front() {
            actions.push(TuiAction::SubmitPrompt(next_prompt));
        }
    }

    fn apply_control_or_error_event(&mut self, event: AgentEvent, width: u16) {
        match event {
            AgentEvent::ContextCompacted {
                checkpoint_id,
                estimated_tokens,
                ..
            } => {
                self.compacting = false;
                self.push_notice(
                    format!("compacted checkpoint {checkpoint_id} (~{estimated_tokens} tokens)"),
                    false,
                    width,
                );
            }
            AgentEvent::ContextPruned {
                pruned_count,
                saved_bytes,
                ..
            } => {
                let kb = saved_bytes / 1024;
                self.push_notice(
                    format!("pruned {pruned_count} stale tool output(s) (~{kb} KB freed)"),
                    false,
                    width,
                );
            }
            AgentEvent::PolicyModeChanged { previous, current } => {
                self.session.policy_mode = current;
                self.push_notice(
                    format!("policy mode: {previous:?} -> {current:?}"),
                    false,
                    width,
                );
            }
            AgentEvent::ThinkingChanged { thinking } => {
                self.session.thinking = thinking.mode;
                self.session.effort = thinking.effort.map(|e| e.as_str().to_owned());
                let desc = self.session.effort.as_deref().unwrap_or("disabled");
                self.push_notice(format!("thinking effort: {desc}"), false, width);
            }
            AgentEvent::ModelChanged { previous, current } => {
                self.session.model_id.clone_from(&current);
                self.push_notice(format!("model: {previous} -> {current}"), false, width);
            }
            AgentEvent::SessionRenamed { title } => {
                self.push_notice(format!("session title: {title}"), false, width);
            }
            AgentEvent::SessionApprovalsCleared { cleared_count } => {
                self.push_notice(
                    format!("cleared {cleared_count} session tool approval(s)"),
                    false,
                    width,
                );
            }
            AgentEvent::SessionForked { new_head_id, .. } => {
                self.push_notice(
                    format!(
                        "rewound/forked head -> {new_head_id} (workspace files on disk unchanged)"
                    ),
                    false,
                    width,
                );
            }
            AgentEvent::Error {
                code,
                message,
                recoverable,
                ..
            } => {
                self.compacting = false;
                if !recoverable {
                    self.flush_pending_thinking(width);
                    self.flush_pending_markdown(width);
                    self.turn_pending = false;
                    self.turn.turn_id = None;
                    self.turn.streaming_tool_calls.clear();
                    self.turn.active_tools.clear();
                    self.follow_up_queue.clear();
                    if matches!(
                        self.overlay,
                        Some(ActiveOverlay::Approval(_) | ActiveOverlay::UserQuestion(_))
                    ) {
                        self.overlay = None;
                    }
                }
                self.push_notice(format!("[error:{code:?}] {message}"), true, width);
            }
            _ => {}
        }
    }

    /// 消费应用层辅助事件。
    pub fn apply_tui_event(&mut self, event: TuiEvent, width: u16) {
        match event {
            TuiEvent::Notice { text, is_error } => self.push_notice(text, is_error, width),
            TuiEvent::CommandReport {
                title,
                body,
                is_diff,
            } => self.push_transcript_and_scrollback(
                TranscriptEntry::CommandReport {
                    title,
                    body,
                    is_diff,
                },
                width,
            ),
            TuiEvent::ContextBreakdown(bd) => {
                self.session.context_utilization_percent = bd.utilization_percent;
                self.session.context_estimated_tokens = bd.total_estimated_tokens;
                self.session.context_window = bd.context_window;
                self.push_transcript_and_scrollback(TranscriptEntry::ContextReport(bd), width);
            }
            TuiEvent::SessionUpdated(info) => self.session = info,
            TuiEvent::ResetSession {
                session,
                banner,
                history,
            } => self.reset_for_session(*session, *banner, history, width),
            TuiEvent::HydrateHistory(entries) => self.hydrate_entries(entries, width),
            TuiEvent::SyncTranscript(entries) => {
                self.transcript.replace_after_banner(entries);
                self.fullscreen.invalidate_cache();
                self.fullscreen.follow_tail = true;
                self.fullscreen.inline_synced_entries = self
                    .fullscreen
                    .inline_synced_entries
                    .min(self.transcript.entries().len());
            }
            TuiEvent::FileIndexReady(files) => {
                self.files.files = files;
                self.files.ready = true;
                self.refresh_autocomplete();
            }
            TuiEvent::ModelCatalogUpdated(models) => {
                self.models = models;
                self.refresh_autocomplete();
                if let Some(ActiveOverlay::ModelPicker(mp)) = &mut self.overlay {
                    mp.refresh_models(self.models.clone());
                }
            }
            TuiEvent::ProviderListUpdated(providers) => {
                self.providers = providers;
                self.refresh_autocomplete();
            }
            TuiEvent::CompactionStarted => {
                self.compacting = true;
                self.compacting_started_tick = self.tick_count;
            }
            TuiEvent::PromptPrepared { text, attachments } => self.push_transcript_and_scrollback(
                TranscriptEntry::UserMessage { text, attachments },
                width,
            ),
            TuiEvent::LocalShellFinished {
                command,
                exit_code,
                notice,
            } => self.push_transcript_and_scrollback(
                TranscriptEntry::LocalShell {
                    command,
                    exit_code,
                    notice,
                },
                width,
            ),
            TuiEvent::GitBranchUpdated(branch) => self.session.git_branch = branch,
            TuiEvent::PricingUpdated(pricing) => {
                self.session.pricing = pricing;
                self.session.estimated_cost_usd =
                    pricing.map(|p| p.estimate_cost_usd(self.session.cumulative_usage));
            }
            other => self.apply_overlay_or_meta_event(other, width),
        }
    }

    fn apply_overlay_or_meta_event(&mut self, event: TuiEvent, width: u16) {
        match event {
            TuiEvent::OpenModelPicker => self.open_model_picker(),
            TuiEvent::OpenSessionPicker(sessions) => self.open_session_picker(sessions),
            TuiEvent::OpenRewindPicker(points) => self.open_rewind_picker(points, width),
            TuiEvent::OpenHelp => self.open_overlay(ActiveOverlay::Help { scroll: 0 }),
            TuiEvent::ShowSetupCard { title, items, hint } => self.push_transcript_and_scrollback(
                TranscriptEntry::SetupCard { title, items, hint },
                width,
            ),
            TuiEvent::OpenAuthOverlay {
                providers,
                focus_provider,
            } => {
                self.open_overlay(ActiveOverlay::Auth(AuthOverlayState::new(
                    providers,
                    focus_provider.as_deref(),
                )));
            }
            TuiEvent::AuthOverlayUpdated {
                providers,
                probe_status,
                notice,
            } => {
                if let Some(ActiveOverlay::Auth(auth)) = &mut self.overlay {
                    if let Some(msg) = notice {
                        auth.status_notice = Some(msg);
                    }
                    auth.update_items(providers, probe_status);
                }
            }
            TuiEvent::OpenSettingsOverlay(snapshot) => {
                self.open_overlay(ActiveOverlay::Settings(SettingsOverlayState::new(snapshot)));
            }
            TuiEvent::SettingsUpdated {
                snapshot,
                status_msg,
            } => {
                if let Some(ActiveOverlay::Settings(st)) = &mut self.overlay {
                    st.update_snapshot(snapshot, status_msg);
                }
            }
            TuiEvent::OpenDoctorOverlay(checks) => {
                self.open_overlay(ActiveOverlay::Doctor(DoctorOverlayState::new(checks)));
            }
            TuiEvent::DoctorUpdated { checks, status_msg } => {
                if let Some(ActiveOverlay::Doctor(doc)) = &mut self.overlay {
                    doc.update_checks(checks, status_msg);
                }
            }
            TuiEvent::BackgroundActivity(activity) => self.bg_activity = activity,
            TuiEvent::OpenStatusBarOverlay => {
                self.open_overlay(ActiveOverlay::StatusBar(Box::new(
                    StatusBarOverlayState::new(self.status_bar.clone()),
                )));
            }
            TuiEvent::OpenQuickSelect(q) => {
                self.open_overlay(ActiveOverlay::QuickSelect(q));
            }
            TuiEvent::StatusBarConfigUpdated(cfg) => {
                self.status_bar = *cfg;
            }
            TuiEvent::StatusBarUpdated { config, status_msg } => {
                self.status_bar = (*config).clone();
                if let Some(ActiveOverlay::StatusBar(sb)) = &mut self.overlay {
                    sb.update_saved(*config, status_msg);
                }
            }
            TuiEvent::MarkdownLineNumbersUpdated(enabled) => {
                self.markdown_line_numbers = enabled;
                self.fullscreen.invalidate_rendered_lines();
            }
            TuiEvent::MouseScrollUpdated(enabled) => {
                self.mouse_scroll_enabled = enabled;
                if !enabled {
                    self.fullscreen.clear_selection();
                }
            }
            TuiEvent::TodosUpdated(items) => {
                self.todos = items;
            }
            TuiEvent::BackgroundJobsUpdated { count, summary } => {
                self.set_bg_jobs(count, summary);
            }
            TuiEvent::ThemeUpdated(cfg) => {
                self.set_theme_config(&cfg);
            }
            _ => {}
        }
    }

    fn reset_for_session(
        &mut self,
        session: TuiSessionInfo,
        banner: BannerInfo,
        history: Vec<TranscriptEntry>,
        width: u16,
    ) {
        self.session = session;
        self.transcript.clear();
        self.pending_md_flush_width = None;
        self.turn = TurnRuntimeState::default();
        self.turn_pending = false;
        self.compacting = false;
        self.steer_sent_count = 0;
        self.follow_up_queue.clear();
        self.todos.clear();
        self.overlay = None;
        self.fullscreen.invalidate_cache();
        self.fullscreen.follow_tail = true;
        if self.screen_mode == ScreenMode::Fullscreen {
            self.fullscreen.inline_synced_entries = 0;
        }
        self.push_transcript_and_scrollback(TranscriptEntry::Banner(banner), width);
        self.hydrate_entries(history, width);
    }

    fn hydrate_entries(&mut self, entries: Vec<TranscriptEntry>, width: u16) {
        let opts = self.md_opts();
        let total = entries.len();
        let skip = total.saturating_sub(MAX_HYDRATE_SCROLLBACK_ENTRIES);
        if skip > 0 && self.emits_inline_scrollback() {
            self.pending_scrollback
                .extend(render_entry_compact_with_opts(
                    &TranscriptEntry::Notice {
                        text: format!("resumed session ({skip} earlier entries omitted)"),
                        is_error: false,
                    },
                    width,
                    &self.theme,
                    false,
                    opts,
                ));
        }
        for (idx, entry) in entries.into_iter().enumerate() {
            if idx >= skip && self.emits_inline_scrollback() {
                self.pending_scrollback
                    .extend(render_entry_compact_with_opts(
                        &entry,
                        width,
                        &self.theme,
                        false,
                        opts,
                    ));
            }
            self.transcript.push(entry);
        }
    }

    fn handle_user_question_overlay_key(
        &mut self,
        mut q: UserQuestionOverlayState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        let maybe_reply = q.handle_key(key);
        if !q.is_empty() {
            self.overlay = Some(ActiveOverlay::UserQuestion(q));
        }
        match maybe_reply {
            Some((call_id, response)) => {
                vec![TuiAction::AnswerUserQuestion { call_id, response }]
            }
            None => Vec::new(),
        }
    }

    fn open_model_picker(&mut self) {
        let mut picker = ModelPickerState::new(self.models.clone());
        picker.select_active(&self.session.provider_id, &self.session.model_id);
        self.open_overlay(ActiveOverlay::ModelPicker(picker));
    }

    fn open_session_picker(&mut self, sessions: Vec<SessionOption>) {
        self.sessions.clone_from(&sessions);
        let picker = SessionPickerState::new(sessions, self.config.workspace_path.clone());
        self.open_overlay(ActiveOverlay::SessionPicker(picker));
    }

    fn open_rewind_picker(&mut self, mut points: Vec<RewindPoint>, width: u16) {
        if points.is_empty() {
            self.push_notice("no user turns in active branch to rewind", false, width);
            return;
        }
        points.reverse();
        let picker = PickerState::new("Rewind Conversation", points, false);
        self.open_overlay(ActiveOverlay::RewindPicker(picker));
    }

    fn handle_cycle_policy_mode(&mut self, width: u16) -> Vec<TuiAction> {
        if self.config.read_only {
            self.push_notice("cannot change mode under --sandbox read-only", true, width);
            return Vec::new();
        }
        let next = if self.session.policy_mode == PolicyMode::Standard {
            PolicyMode::AutoEdit
        } else if self.session.policy_mode == PolicyMode::AutoEdit {
            PolicyMode::Plan
        } else {
            PolicyMode::Standard
        };
        vec![TuiAction::SetPolicyMode(next)]
    }

    fn handle_overlay_key(&mut self, key: KeyEvent, width: u16) -> Vec<TuiAction> {
        let Some(overlay) = self.overlay.take() else {
            return Vec::new();
        };
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return match overlay {
                ActiveOverlay::Approval(_) | ActiveOverlay::UserQuestion(_) => {
                    vec![TuiAction::Cancel]
                }
                _ => Vec::new(),
            };
        }
        match overlay {
            ActiveOverlay::Approval(app) => self.handle_approval_overlay_key(app, key, width),
            ActiveOverlay::UserQuestion(q) => self.handle_user_question_overlay_key(q, key),
            ActiveOverlay::ModelPicker(mp) => self.handle_model_picker_key(mp, key),
            ActiveOverlay::SessionPicker(sp) => self.handle_session_picker_key(sp, key),
            ActiveOverlay::RewindPicker(picker) => {
                self.handle_rewind_picker_key(picker, key, width)
            }
            ActiveOverlay::Auth(mut auth) => {
                let (keep, acts) = auth.handle_key(key);
                if keep {
                    self.overlay = Some(ActiveOverlay::Auth(auth));
                }
                acts
            }
            ActiveOverlay::Settings(mut settings) => {
                let (keep, acts) = settings.handle_key(key);
                for act in &acts {
                    if let TuiAction::UpdateSetting { key: k, value: v } = act
                        && k == "show_live_thinking"
                    {
                        self.fullscreen.clear_selection();
                        self.show_live_thinking = v == "true";
                    }
                }
                let leaves_settings = acts.iter().any(|a| {
                    matches!(
                        a,
                        TuiAction::OpenAuthForProvider(_)
                            | TuiAction::OpenStatusBar
                            | TuiAction::OpenDoctor
                            | TuiAction::ExecuteSlash { .. }
                    )
                });
                if keep && !leaves_settings {
                    self.overlay = Some(ActiveOverlay::Settings(settings));
                }
                acts
            }
            ActiveOverlay::StatusBar(mut sb) => {
                let (keep, acts) = sb.handle_key(key);
                self.status_bar = sb.config.clone();
                if keep {
                    self.overlay = Some(ActiveOverlay::StatusBar(sb));
                }
                acts
            }
            ActiveOverlay::Doctor(mut doctor) => {
                let (keep, acts) = doctor.handle_key(key);
                let leaves_doctor = acts.iter().any(|a| {
                    matches!(
                        a,
                        TuiAction::RunDoctorRepair { repair_id }
                            if repair_id.starts_with("configure_credentials:")
                    )
                });
                if keep && !leaves_doctor {
                    self.overlay = Some(ActiveOverlay::Doctor(doctor));
                }
                acts
            }
            ActiveOverlay::QuickSelect(q) => self.handle_quick_select_key(q, key, width),
            ActiveOverlay::Help { mut scroll } => {
                let no_ctrl_alt = !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')
                        if !matches!(key.code, KeyCode::Char(_)) || no_ctrl_alt =>
                    {
                        return Vec::new();
                    }
                    KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || no_ctrl_alt => {
                        scroll = scroll.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j')
                        if key.code == KeyCode::Down || no_ctrl_alt =>
                    {
                        scroll = scroll.saturating_add(1);
                    }
                    _ => {}
                }
                self.overlay = Some(ActiveOverlay::Help { scroll });
                Vec::new()
            }
        }
    }

    fn handle_quick_select_key(
        &mut self,
        mut q: QuickSelectOverlayState,
        key: KeyEvent,
        width: u16,
    ) -> Vec<TuiAction> {
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if key.code == KeyCode::Esc || no_ctrl_alt => {
                Vec::new()
            }
            KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || no_ctrl_alt => {
                if !q.items.is_empty() {
                    q.selected = q.selected.checked_sub(1).unwrap_or(q.items.len() - 1);
                }
                self.overlay = Some(ActiveOverlay::QuickSelect(q));
                Vec::new()
            }
            KeyCode::Down | KeyCode::Char('j') if key.code == KeyCode::Down || no_ctrl_alt => {
                if !q.items.is_empty() {
                    q.selected = (q.selected + 1) % q.items.len();
                }
                self.overlay = Some(ActiveOverlay::QuickSelect(q));
                Vec::new()
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let Some(item) = q.items.get(q.selected).cloned() else {
                    return Vec::new();
                };
                if item.locked {
                    self.push_notice(
                        format!("{} is locked: {}", item.label, item.description),
                        true,
                        width,
                    );
                    self.overlay = Some(ActiveOverlay::QuickSelect(q));
                    return Vec::new();
                }
                vec![TuiAction::ExecuteSlash {
                    name: q.command_name,
                    args: item.value,
                }]
            }
            _ => {
                self.overlay = Some(ActiveOverlay::QuickSelect(q));
                Vec::new()
            }
        }
    }

    fn handle_approval_reason_key(
        &mut self,
        mut app: ApprovalOverlayState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        match key.code {
            KeyCode::Esc => {
                app.editing_reason = false;
                app.reason_input.clear();
                app.reason_cursor = 0;
                self.overlay = Some(ActiveOverlay::Approval(app));
            }
            KeyCode::Enter => {
                let reason = app.reason_input.trim().to_owned();
                let call_id = app.pop_front().map(|r| r.call_id);
                if !app.queue.is_empty() {
                    self.overlay = Some(ActiveOverlay::Approval(app));
                }
                if let Some(cid) = call_id {
                    return vec![TuiAction::ApprovalResponse {
                        call_id: cid,
                        decision: ApprovalDecision::Deny {
                            reason: (!reason.is_empty()).then_some(reason),
                        },
                        switch_to_auto_edit: false,
                    }];
                }
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                app.page_preview(key.code == KeyCode::PageDown);
                self.overlay = Some(ActiveOverlay::Approval(app));
            }
            _ => {
                let _ =
                    SingleLineInput::edit_key(&mut app.reason_input, &mut app.reason_cursor, key);
                self.overlay = Some(ActiveOverlay::Approval(app));
            }
        }
        Vec::new()
    }

    fn handle_approval_overlay_key(
        &mut self,
        mut app: ApprovalOverlayState,
        key: KeyEvent,
        width: u16,
    ) -> Vec<TuiAction> {
        if app.editing_reason {
            return self.handle_approval_reason_key(app, key);
        }

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let hotkeys_locked = self.tick_count < app.hotkeys_armed_after_tick;
        let choice = match key.code {
            KeyCode::PageUp | KeyCode::PageDown => {
                app.page_preview(key.code == KeyCode::PageDown);
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
            KeyCode::Char('y' | 'Y') if no_ctrl_alt && !hotkeys_locked => Some(0usize),
            KeyCode::Char('s' | 'S') if no_ctrl_alt && !hotkeys_locked => Some(1usize),
            KeyCode::Char('e' | 'E') if no_ctrl_alt && !hotkeys_locked => Some(2usize),
            KeyCode::Char('n' | 'N') | KeyCode::Esc if key.code == KeyCode::Esc || no_ctrl_alt => {
                Some(3usize)
            }
            KeyCode::Char('r' | 'R') if no_ctrl_alt => {
                app.editing_reason = true;
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
            KeyCode::Left | KeyCode::Up => {
                app.selected = app.selected.checked_sub(1).unwrap_or(3);
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                app.selected = (app.selected + 1) % 4;
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
            KeyCode::Enter if !hotkeys_locked => Some(app.selected),
            _ => {
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
        };

        let Some(choice_idx) = choice else {
            return Vec::new();
        };
        self.apply_approval_choice(app, choice_idx, width)
    }

    fn apply_approval_choice(
        &mut self,
        mut app: ApprovalOverlayState,
        choice_idx: usize,
        width: u16,
    ) -> Vec<TuiAction> {
        if choice_idx == 2 && self.config.read_only {
            self.push_notice("auto-edit disabled under --sandbox read-only", true, width);
            self.overlay = Some(ActiveOverlay::Approval(app));
            return Vec::new();
        }
        let session_decision = if choice_idx == 1 {
            let Some(dec) = app
                .queue
                .front()
                .and_then(crate::popup::PendingApproval::session_approval_decision)
            else {
                self.push_notice(
                    "session approval unavailable for compound/network shell command; use [y] Once",
                    true,
                    width,
                );
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            };
            Some(dec)
        } else {
            None
        };
        let req = app.pop_front();
        if !app.queue.is_empty() {
            self.overlay = Some(ActiveOverlay::Approval(app));
        }
        let Some(pending) = req else {
            return Vec::new();
        };
        let (decision, switch_to_auto_edit) = match choice_idx {
            0 => (ApprovalDecision::ApproveOnce, false),
            1 => (
                session_decision.unwrap_or(ApprovalDecision::ApproveForSession),
                false,
            ),
            2 => (ApprovalDecision::ApproveOnce, true),
            _ => (
                ApprovalDecision::Deny {
                    reason: Some("denied by user in TUI prompt".to_owned()),
                },
                false,
            ),
        };
        vec![TuiAction::ApprovalResponse {
            call_id: pending.call_id,
            decision,
            switch_to_auto_edit,
        }]
    }

    fn handle_model_picker_key(
        &mut self,
        mut mp: ModelPickerState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Tab if mp.discovered.take().is_some() => {
                "Switch Model".clone_into(&mut mp.picker.title);
                mp.ready_only = true;
                mp.refilter();
            }
            KeyCode::Char('k') if ctrl => {
                let pid = mp.picker.selected_item().map(|m| m.provider_id.clone());
                return vec![TuiAction::OpenAuthForProvider(pid)];
            }
            KeyCode::F(5) => {
                self.overlay = Some(ActiveOverlay::ModelPicker(mp));
                return vec![TuiAction::SyncModelsCatalog];
            }
            KeyCode::Up => mp.picker.select_prev(),
            KeyCode::Down => mp.picker.select_next(),
            KeyCode::Enter => {
                if let Some(m) = mp.picker.selected_item() {
                    return vec![TuiAction::SwitchModel(format!(
                        "{}/{}",
                        m.provider_id, m.model_id
                    ))];
                }
                if !mp.has_any_ready() && mp.picker.filter.trim().is_empty() {
                    return vec![TuiAction::OpenAuthForProvider(None)];
                }
                return Vec::new();
            }
            _ => {
                let prev = mp.picker.filter.clone();
                if SingleLineInput::edit_key(
                    &mut mp.picker.filter,
                    &mut mp.picker.filter_cursor,
                    key,
                ) && mp.picker.filter != prev
                {
                    mp.refilter();
                }
            }
        }
        self.overlay = Some(ActiveOverlay::ModelPicker(mp));
        Vec::new()
    }

    fn handle_session_picker_key(
        &mut self,
        mut sp: SessionPickerState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if let Some((sid, mut draft)) = sp.renaming.take() {
            match key.code {
                KeyCode::Esc => {
                    sp.renaming_cursor = 0;
                }
                KeyCode::Enter => {
                    let title = draft.trim().to_owned();
                    sp.renaming_cursor = 0;
                    self.overlay = Some(ActiveOverlay::SessionPicker(sp));
                    if !title.is_empty() {
                        return vec![TuiAction::RenameSession {
                            session_id: sid,
                            title,
                        }];
                    }
                    return Vec::new();
                }
                _ => {
                    let _ = SingleLineInput::edit_key(&mut draft, &mut sp.renaming_cursor, key);
                    sp.renaming = Some((sid, draft));
                }
            }
            self.overlay = Some(ActiveOverlay::SessionPicker(sp));
            return Vec::new();
        }

        if let Some(target_sid) = sp.confirm_delete.take() {
            if matches!(key.code, KeyCode::Char('y' | 'Y')) && !ctrl && !alt {
                self.overlay = Some(ActiveOverlay::SessionPicker(sp));
                return vec![TuiAction::DeleteSession(target_sid)];
            }
            self.overlay = Some(ActiveOverlay::SessionPicker(sp));
            return Vec::new();
        }

        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Tab => {
                sp.picker.show_all = !sp.picker.show_all;
                sp.refilter();
            }
            KeyCode::Char('r') if ctrl => {
                if let Some(s) = sp.picker.selected_item() {
                    let init = s.title.clone().unwrap_or_default();
                    sp.renaming_cursor = init.len();
                    sp.renaming = Some((s.id, init));
                    sp.status_msg = None;
                }
            }
            KeyCode::Char('e') if ctrl => {
                if let Some(s) = sp.picker.selected_item() {
                    let sid = s.id;
                    self.overlay = Some(ActiveOverlay::SessionPicker(sp));
                    return vec![TuiAction::ExportSession(sid)];
                }
            }
            KeyCode::Char('x') if ctrl => {
                if let Some(s) = sp.picker.selected_item() {
                    if s.is_current {
                        sp.status_msg = Some(("Cannot delete active session".to_owned(), true));
                    } else {
                        sp.confirm_delete = Some(s.id);
                    }
                }
            }
            KeyCode::Up => sp.picker.select_prev(),
            KeyCode::Down => sp.picker.select_next(),
            KeyCode::Enter => {
                return sp
                    .picker
                    .selected_item()
                    .map(|s| vec![TuiAction::SwitchSession(s.id)])
                    .unwrap_or_default();
            }
            _ => {
                let prev = sp.picker.filter.clone();
                if SingleLineInput::edit_key(
                    &mut sp.picker.filter,
                    &mut sp.picker.filter_cursor,
                    key,
                ) && sp.picker.filter != prev
                {
                    sp.refilter();
                }
            }
        }
        self.overlay = Some(ActiveOverlay::SessionPicker(sp));
        Vec::new()
    }

    fn handle_rewind_picker_key(
        &mut self,
        mut picker: PickerState<RewindPoint>,
        key: KeyEvent,
        width: u16,
    ) -> Vec<TuiAction> {
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Up => picker.select_prev(),
            KeyCode::Down => picker.select_next(),
            KeyCode::Enter => {
                if let Some(rp) = picker.selected_item() {
                    if let Some(parent_id) = rp.parent_entry_id {
                        return vec![TuiAction::ForkToEntry(parent_id)];
                    }
                    self.push_notice(
                        "cannot rewind past session root; use /new to start fresh",
                        false,
                        width,
                    );
                }
                return Vec::new();
            }
            _ => {
                let prev = picker.filter.clone();
                if SingleLineInput::edit_key(&mut picker.filter, &mut picker.filter_cursor, key)
                    && picker.filter != prev
                {
                    picker.refilter(|r| Some(format!("{} {}", r.turn_index, r.preview)));
                }
            }
        }
        self.overlay = Some(ActiveOverlay::RewindPicker(picker));
        Vec::new()
    }

    fn accept_autocomplete(&mut self) {
        let Some(item) = self.autocomplete.current().cloned() else {
            return;
        };
        let (start, end) = self.autocomplete.replace_range;
        let replacement = if item.append_space {
            format!("{} ", item.replacement)
        } else {
            item.replacement
        };
        self.composer.replace_range(start, end, &replacement);
        self.autocomplete.navigated = false;
        self.refresh_autocomplete();
    }

    /// 根据当前输入框文本与光标位置重新计算自动补全候选（外部更新输入框文本后应调用）。
    pub fn refresh_autocomplete(&mut self) {
        self.autocomplete.navigated = false;
        if self.composer.is_reverse_searching() {
            self.autocomplete.clear();
            return;
        }
        self.autocomplete.recompute(
            self.composer.text(),
            self.composer.cursor(),
            &self.commands,
            &self.models,
            &self.sessions,
            &self.providers,
            &self.files,
        );
    }

    fn submit_composer_input(&mut self, width: u16) -> Vec<TuiAction> {
        self.fullscreen.clear_selection();
        let submitted = self.composer.take_submission();
        self.autocomplete.clear();
        if submitted.is_empty() {
            if !self.session.provider_ready && !self.is_busy() && !self.compacting {
                return vec![TuiAction::OpenAuthForProvider(None)];
            }
            return Vec::new();
        }
        self.composer.push_history(&submitted);

        let slash_rest = submitted.strip_prefix('/').or_else(|| {
            (!submitted.contains('\n'))
                .then(|| submitted.trim_start().strip_prefix('/'))
                .flatten()
        });
        if let Some(after_slash) = slash_rest {
            let mut parts = after_slash.splitn(2, char::is_whitespace);
            let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            let args = parts
                .next()
                .map_or_else(String::new, |s| s.trim().to_owned());
            return vec![TuiAction::ExecuteSlash { name, args }];
        }

        if self.compacting {
            self.push_notice(
                "wait for compaction to finish or press Esc to cancel",
                false,
                width,
            );
            return Vec::new();
        }

        if self.is_busy() {
            self.steer_sent_count = self.steer_sent_count.saturating_add(1);
            return vec![TuiAction::Steer(submitted)];
        }

        let bang_rest = submitted.strip_prefix('!').or_else(|| {
            (!submitted.contains('\n'))
                .then(|| submitted.trim_start().strip_prefix('!'))
                .flatten()
        });
        if let Some(cmd) = bang_rest {
            return vec![TuiAction::RunLocalShell(cmd.trim().to_owned())];
        }

        vec![TuiAction::SubmitPrompt(submitted)]
    }

    fn last_assistant_reply(&self) -> Option<String> {
        self.transcript.entries().iter().rev().find_map(|entry| {
            if let TranscriptEntry::AssistantMarkdown { markdown } = entry
                && !markdown.trim().is_empty()
            {
                Some(markdown.clone())
            } else {
                None
            }
        })
    }

    fn flush_pending_thinking(&mut self, width: u16) {
        if self.turn.thinking_buf.is_empty() {
            return;
        }
        self.fullscreen.clear_selection();
        let text = std::mem::take(&mut self.turn.thinking_buf);
        let started_ms = self
            .turn
            .thinking_started_ms
            .take()
            .unwrap_or(self.elapsed_ms);
        let _ = self.turn.thinking_started_tick.take();
        let duration_ms = self.elapsed_ms.saturating_sub(started_ms);
        let line_count = text.lines().count().max(1);
        let entry = TranscriptEntry::Thinking {
            text,
            duration_ms,
            line_count,
        };
        if self.emits_inline_scrollback() {
            let opts = self.md_opts();
            let rendered = render_entry_compact_with_opts(
                &entry,
                width,
                &self.theme,
                self.show_live_thinking,
                opts,
            );
            self.pending_scrollback.extend(rendered);
        }
        self.transcript.push(entry);
    }

    fn flush_pending_markdown(&mut self, width: u16) {
        self.pending_md_flush_width = None;
        self.fullscreen.invalidate_streaming_cache();
        if self.emits_inline_scrollback() {
            let opts = self.md_opts();
            let (full, tail) = self
                .turn
                .markdown
                .finish_with_opts(width, &self.theme, opts);
            if !full.is_empty() {
                self.transcript
                    .push(TranscriptEntry::AssistantMarkdown { markdown: full });
                self.pending_scrollback.extend(tail);
                self.pending_scrollback.push(ratatui::text::Line::default());
            }
        } else {
            // Fullscreen 模式跳过冗余 Inline Markdown 渲染，直接无开销落盘原文
            let full = self.turn.markdown.take_raw_and_clear();
            if !full.is_empty() {
                self.transcript
                    .push(TranscriptEntry::AssistantMarkdown { markdown: full });
            }
        }
    }

    fn push_notice(&mut self, text: impl Into<String>, is_error: bool, width: u16) {
        self.push_transcript_and_scrollback(
            TranscriptEntry::Notice {
                text: text.into(),
                is_error,
            },
            width,
        );
    }

    fn push_transcript_and_scrollback(&mut self, entry: TranscriptEntry, width: u16) {
        if let Some(w) = self.pending_md_flush_width.take() {
            self.flush_streaming_markdown_scrollback(w);
        }
        if self.emits_inline_scrollback() {
            let opts = self.md_opts();
            let lines = render_entry_compact_with_opts(
                &entry,
                width,
                &self.theme,
                self.show_live_thinking,
                opts,
            );
            self.pending_scrollback.extend(lines);
        }
        self.transcript.push(entry);
    }
}

// Block writes before dispatch: runtime reconfiguration rejects active turns and compaction.
fn requires_idle_runtime(action: &TuiAction) -> bool {
    match action {
        TuiAction::SaveProviderAuth { .. }
        | TuiAction::RemoveProviderAuth { .. }
        | TuiAction::ReloadConfigFromDisk
        | TuiAction::RunDoctorRepairAll
        | TuiAction::RefreshDoctor
        | TuiAction::SwitchModel(_)
        | TuiAction::SwitchSession(_)
        | TuiAction::ForkToEntry(_) => true,
        TuiAction::RunDoctorRepair { repair_id } => {
            !repair_id.starts_with("configure_credentials:") && repair_id != "sync_catalog_cache"
        }
        TuiAction::UpdateSetting { key, .. } => !matches!(
            key.as_str(),
            "show_live_thinking"
                | "fullscreen"
                | "markdown_line_numbers"
                | "mouse_scroll"
                | "load_project_memory"
        ),
        _ => false,
    }
}

fn handle_overlay_paste(overlay: &mut ActiveOverlay, raw: &str, _ws: &str) {
    match overlay {
        ActiveOverlay::Approval(app) => {
            if app.editing_reason {
                SingleLineInput::paste_into(&mut app.reason_input, &mut app.reason_cursor, raw);
            }
        }
        ActiveOverlay::UserQuestion(q) => {
            if q.editing_freeform {
                let mut cur = q.freeform_input.len();
                SingleLineInput::paste_into(&mut q.freeform_input, &mut cur, raw);
            }
        }
        ActiveOverlay::ModelPicker(mp) => {
            SingleLineInput::paste_into(&mut mp.picker.filter, &mut mp.picker.filter_cursor, raw);
            mp.refilter();
        }
        ActiveOverlay::SessionPicker(sp) => {
            if let Some((_, ref mut draft)) = sp.renaming {
                SingleLineInput::paste_into(draft, &mut sp.renaming_cursor, raw);
            } else {
                SingleLineInput::paste_into(
                    &mut sp.picker.filter,
                    &mut sp.picker.filter_cursor,
                    raw,
                );
                sp.refilter();
            }
        }
        ActiveOverlay::RewindPicker(p) => {
            SingleLineInput::paste_into(&mut p.filter, &mut p.filter_cursor, raw);
            p.refilter(|r| Some(format!("{} {}", r.turn_index, r.preview)));
        }
        ActiveOverlay::Auth(auth) => auth.handle_paste(raw),
        ActiveOverlay::Settings(settings) => settings.handle_paste(raw),
        ActiveOverlay::StatusBar(_)
        | ActiveOverlay::Doctor(_)
        | ActiveOverlay::QuickSelect(_)
        | ActiveOverlay::Help { .. } => {}
    }
}

fn extract_tool_call_preview_hint(tool_name: &str, raw_json: &str) -> Option<(String, bool)> {
    let keys: &[&str] = match tool_name {
        "read_file" | "list_dir" | "edit_file" | "multi_edit" | "write_file" => &["path"],
        "shell_exec" | "shell_bg_start" => &["command"],
        "shell_bg_poll" | "shell_bg_stop" => &["job_id"],
        "glob" | "grep" => &["pattern", "path"],
        "ask_user" => &["question"],
        "spawn_subagent" => &["task", "prompt"],
        _ => &["path", "command", "pattern", "query", "url"],
    };
    for &key in keys {
        if let Some((val, closed)) = extract_partial_json_string_field(raw_json, key) {
            let single = val.split_whitespace().collect::<Vec<_>>().join(" ");
            if !single.is_empty() {
                return Some((single, closed));
            }
        }
    }
    None
}

fn extract_partial_json_string_field(raw: &str, key: &str) -> Option<(String, bool)> {
    let pattern = format!("\"{key}\"");
    let mut offset = 0usize;
    while let Some(rel) = raw.get(offset..)?.find(&pattern) {
        let pos = offset + rel;
        offset = pos + pattern.len();
        // 跳过出现在先前字符串值内部被反斜杠转义的 `\"key\"`
        let backslashes = raw[..pos].bytes().rev().take_while(|&b| b == b'\\').count();
        if backslashes % 2 == 1 {
            continue;
        }
        // 紧随键名之后（仅允许空白）必须直接是冒号 `:`，避免误跨到后续字段
        let Some(after_colon) = raw
            .get(pos + pattern.len()..)
            .map(str::trim_start)
            .and_then(|s| s.strip_prefix(':'))
        else {
            continue;
        };
        let Some(body) = after_colon.trim_start().strip_prefix('"') else {
            continue;
        };

        let mut out = String::new();
        let mut chars = body.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '"' => {
                    closed = true;
                    break;
                }
                '\\' => match chars.next() {
                    Some('n' | 't') => out.push(' '),
                    Some('r') => {}
                    Some(esc) => out.push(esc),
                    None => break,
                },
                other => out.push(other),
            }
            if out.len() >= 96 {
                break;
            }
        }
        // 只有在字段值已闭合或足够长时返回；未闭合时允许调用方继续增量刷新
        if closed || out.len() >= 16 {
            return Some((out, closed));
        }
        return None;
    }
    None
}

#[cfg(test)]
mod tests {
    use medal_protocol::{CapabilityKind, ToolCallId};
    use serde_json::json;

    use super::*;
    use crate::popup::SlashCompleterKind;
    use crate::terminal::{InlineTerminal, TestSurface};
    use crate::widgets::{desired_viewport_height, render_inline_viewport};

    fn test_state() -> TuiState {
        let cfg = TuiConfig {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            workspace_name: "medal".to_owned(),
            workspace_path: "/tmp/medal".to_owned(),
            sandbox_enabled: true,
            read_only: false,
            use_color: true,
            initial_fullscreen: false,
            mouse_scroll: true,
            markdown_line_numbers: true,
            status_bar: StatusBarConfig::default(),
            memory_count: 1,
            builtin_command_count: 29,
            custom_command_count: 0,
        };
        let sess = TuiSessionInfo {
            session_id: SessionId::new(),
            model_id: "claude-sonnet-5-6".to_owned(),
            provider_id: "anthropic".to_owned(),
            provider_ready: true,
            api_key_status: "env:ANTHROPIC_API_KEY".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            thinking: ThinkingMode::Adaptive {
                display: medal_core::ThinkingDisplay::Summarized,
            },
            effort: Some("medium".to_owned()),
            policy_mode: PolicyMode::Standard,
            context_utilization_percent: 12,
            context_estimated_tokens: 120_000,
            context_window: 1_000_000,
            cumulative_usage: TokenUsage::default(),
            estimated_cost_usd: None,
            pricing: None,
            git_branch: Some("main".to_owned()),
        };
        let cmds = vec![
            SlashCommandItem {
                name: "model".to_owned(),
                aliases: vec!["m".to_owned()],
                category: "Model".to_owned(),
                arg_hint: Some("[model_id]".to_owned()),
                summary: "Switch model".to_owned(),
                completer: SlashCompleterKind::ModelId,
            },
            SlashCommandItem {
                name: "help".to_owned(),
                aliases: vec!["?".to_owned()],
                category: "Diagnostics".to_owned(),
                arg_hint: None,
                summary: "Show help".to_owned(),
                completer: SlashCompleterKind::CommandName,
            },
        ];
        let models = vec![ModelOption {
            provider_id: "anthropic".to_owned(),
            model_id: "claude-sonnet-5-6".to_owned(),
            display_name: "Claude Sonnet 5.6".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            input_per_mtok: Some(3.0),
            output_per_mtok: Some(15.0),
            auth_ready: true,
            auth_tag: Some("env".to_owned()),
        }];
        TuiState::new(cfg, sess, cmds, models, 100)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn keybindings_steer_followup_approval_and_fullscreen_viewer_work_end_to_end() {
        let mut state = test_state();
        assert_ne!(state.take_pending_scrollback(), Vec::new());

        // 1. Shift+Tab 循环切换模式
        let actions = state.handle_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            100,
            30,
        );
        assert_eq!(
            actions,
            vec![TuiAction::SetPolicyMode(PolicyMode::AutoEdit)]
        );

        // 2. 启动 Turn 并接收思考、工具、审批，运行中 Enter 发送 Steer、Alt+Enter 排队 Follow-up
        let tid = TurnId::new();
        let cid = ToolCallId::new("c1").unwrap();
        state.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 100);
        assert!(state.needs_animation_tick());

        for c in "steer me".chars() {
            state.handle_key(key(KeyCode::Char(c)), 100, 30);
        }
        let steer_act = state.handle_key(key(KeyCode::Enter), 100, 30);
        assert_eq!(steer_act, vec![TuiAction::Steer("steer me".to_owned())]);

        for c in "next task".chars() {
            state.handle_key(key(KeyCode::Char(c)), 100, 30);
        }
        let queue_act = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), 100, 30);
        assert_eq!(queue_act, Vec::new());
        assert_eq!(state.follow_up_queue.len(), 1);

        // 3. 审批请求队列与 edit_file Diff 预览渲染
        state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: cid.clone(),
                tool_name: "edit_file".to_owned(),
                input: json!({
                    "path": "src/lib.rs",
                    "old_text": "let a = 1;",
                    "new_text": "let a = 2;"
                }),
                capability: CapabilityKind::FsWrite,
                reason: "write requires confirmation".to_owned(),
            },
            100,
        );
        assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

        // 4. 在 TestSurface 上无异常渲染标准尺寸与窄终端尺寸
        for (w, h) in [(120u16, 40u16), (60u16, 18u16)] {
            let mut term = InlineTerminal::new(TestSurface::new(w, h)).unwrap();
            let desired = desired_viewport_height(&state, w, h);
            term.sync_inline_frame(&[], desired, |area, buf| {
                render_inline_viewport(&state, area, h, buf)
            })
            .unwrap();
        }

        // 按 [e] 切换到 auto-edit 并批准
        let app_res = state.handle_key(key(KeyCode::Char('e')), 100, 30);
        assert_eq!(
            app_res,
            vec![TuiAction::ApprovalResponse {
                call_id: cid,
                decision: ApprovalDecision::ApproveOnce,
                switch_to_auto_edit: true,
            }]
        );

        // 5. TurnCompleted 应自动弹出 Follow-up 队列提交下一轮
        let next_actions = state.apply_agent_event(
            AgentEvent::TurnCompleted {
                turn_id: tid,
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
            100,
        );
        assert_eq!(
            next_actions,
            vec![TuiAction::SubmitPrompt("next task".to_owned())]
        );
        assert!(!state.needs_animation_tick());
    }

    #[test]
    fn read_only_sandbox_blocks_mode_cycling_and_auto_edit_approval() {
        let mut state = test_state();
        state.config.read_only = true;
        let acts = state.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), 80, 24);
        assert_eq!(acts, Vec::new());
        assert_ne!(state.take_pending_scrollback(), Vec::new());
    }

    #[test]
    fn idle_viewport_hides_slash_hints_until_slash_and_confirms_quit() {
        let mut state = test_state();
        let _ = state.take_pending_scrollback();
        let mut term = InlineTerminal::new(TestSurface::new(100, 30)).unwrap();
        let desired = desired_viewport_height(&state, 100, 30);
        assert_eq!(desired, 4);
        term.sync_inline_frame(&[], desired, |area, buf| {
            render_inline_viewport(&state, area, 30, buf)
        })
        .unwrap();
        let idle = (0..desired)
            .map(|y| term.surface().row_text(y))
            .collect::<String>();
        assert!(!idle.contains("/help"));
        assert_eq!(idle.matches('/').count(), 0);
        state.handle_key(key(KeyCode::Char('/')), 100, 30);
        assert!(state.autocomplete.visible);
        assert!(
            state
                .autocomplete
                .items
                .iter()
                .any(|item| item.replacement == "/model")
        );
        state.handle_key(key(KeyCode::Backspace), 100, 30);

        state.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            100,
            30,
        );
        assert!(state.ctrl_c_armed());

        term.sync_inline_frame(&[], desired, |area, buf| {
            render_inline_viewport(&state, area, 30, buf)
        })
        .unwrap();
        assert!(
            term.surface()
                .row_text(desired - 1)
                .contains("Ctrl+C again to exit"),
            "missing footer prompt: {:?}",
            term.surface().row_text(desired - 1)
        );
    }

    #[test]
    fn overlays_clear_on_ctrl_c_and_turn_completion_and_failure_clears_queue() {
        let mut state = test_state();
        let tid = TurnId::new();
        let cid = ToolCallId::new("c1").unwrap();
        state.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 100);
        state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: cid,
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "ls"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            100,
        );
        assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

        // Ctrl+C 在审批浮窗激活时应关闭浮窗并触发取消
        let acts = state.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            100,
            30,
        );
        assert_eq!(acts, vec![TuiAction::Cancel]);
        assert!(state.overlay.is_none());

        // TurnCompleted（含 Failed）应清理残留审批与 Follow-up 队列
        state.follow_up_queue.push_back("queued".to_owned());
        state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: ToolCallId::new("c2").unwrap(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "pwd"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            100,
        );
        let follow = state.apply_agent_event(
            AgentEvent::TurnCompleted {
                turn_id: tid,
                usage: TokenUsage::default(),
                stop_reason: StopReason::Failed,
            },
            100,
        );
        assert_eq!(follow, Vec::new());
        assert!(state.overlay.is_none());
        assert_eq!(state.follow_up_queue, VecDeque::new());

        // Ctrl+C 也应关闭 ModelPicker 浮窗
        state.apply_tui_event(TuiEvent::OpenModelPicker, 100);
        assert!(matches!(state.overlay, Some(ActiveOverlay::ModelPicker(_))));
        let close_acts = state.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            100,
            30,
        );
        assert_eq!(close_acts, Vec::new());
        assert!(state.overlay.is_none());
    }

    #[test]
    fn backslash_continuation_and_sync_transcript_work_cleanly() {
        let mut state = test_state();
        let _ = state.take_pending_scrollback();

        // Enter 在奇数尾随反斜杠时删掉该反斜杠并换行
        for c in "line1\\".chars() {
            state.handle_key(key(KeyCode::Char(c)), 100, 30);
        }
        assert_eq!(state.handle_key(key(KeyCode::Enter), 100, 30), Vec::new());
        for c in "line2".chars() {
            state.handle_key(key(KeyCode::Char(c)), 100, 30);
        }
        let submit = state.handle_key(key(KeyCode::Enter), 100, 30);
        assert_eq!(
            submit,
            vec![TuiAction::SubmitPrompt("line1\nline2".to_owned())]
        );

        // Shift+Enter 在双反斜杠后必须保留全部反斜杠
        for c in "path\\\\".chars() {
            state.handle_key(key(KeyCode::Char(c)), 100, 30);
        }
        state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), 100, 30);
        for c in "next".chars() {
            state.handle_key(key(KeyCode::Char(c)), 100, 30);
        }
        let submit2 = state.handle_key(key(KeyCode::Enter), 100, 30);
        assert_eq!(
            submit2,
            vec![TuiAction::SubmitPrompt("path\\\\\nnext".to_owned())]
        );

        // SyncTranscript 保留 Banner 并原地同步最新分支，不写重复 Scrollback
        state.apply_tui_event(
            TuiEvent::SyncTranscript(vec![TranscriptEntry::Notice {
                text: "synced".to_owned(),
                is_error: false,
            }]),
            100,
        );
        assert_eq!(state.take_pending_scrollback(), Vec::new());
        assert_eq!(state.transcript.entries().len(), 2);
        assert!(matches!(
            state.transcript.entries()[0],
            TranscriptEntry::Banner(_)
        ));
        assert!(matches!(
            &state.transcript.entries()[1],
            TranscriptEntry::Notice { text, .. } if text == "synced"
        ));
    }

    #[test]
    fn shell_approval_pages_show_command_tail_and_reset_for_next_request() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut state = test_state();
        let tid = TurnId::new();
        for (id, input) in [
            (
                "first",
                json!({"command": format!("echo {}\necho LAST", "界".repeat(40)),
                "allow_network": true, "cwd": "src"}),
            ),
            ("second", json!({"command": "echo ok"})),
        ] {
            state.apply_agent_event(
                AgentEvent::ApprovalRequested {
                    turn_id: tid,
                    call_id: ToolCallId::new(id).unwrap(),
                    tool_name: "shell_exec".to_owned(),
                    input,
                    capability: CapabilityKind::ProcessExec,
                    reason: "confirm".to_owned(),
                },
                32,
            );
        }
        let render = |state: &TuiState| {
            let Some(ActiveOverlay::Approval(app)) = &state.overlay else {
                panic!("expected pending approval");
            };
            let area = Rect::new(0, 0, 32, 9);
            let mut buf = Buffer::empty(area);
            app.render(area, &mut buf, &state.theme, false);
            buf.content()
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
        };
        let first = render(&state);
        assert!(first.contains("allow_network: true"));
        assert!(first.contains("cwd: \"src\""));
        assert!(first.contains("PgUp/PgDn"));
        assert!(!first.contains("LAST"));
        assert_eq!(state.handle_key(key(KeyCode::PageDown), 32, 20), Vec::new());
        assert!(render(&state).contains("| echo LAST"));
        assert_eq!(state.handle_key(key(KeyCode::PageUp), 32, 20), Vec::new());
        assert_eq!(render(&state), first);
        state.handle_key(key(KeyCode::PageDown), 32, 20);
        state.handle_key(key(KeyCode::Char('n')), 32, 20);
        let second = render(&state);
        assert!(second.contains("allow_network: false"));
        assert!(second.contains("$ echo ok"));
    }

    #[test]
    fn edit_and_reason_paging_and_zero_preview_height_work() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut state = test_state();
        let tid = TurnId::new();
        let old = "line1\nline2\nline3\nline4\nline5\nline6\n";
        let new = "line1\nline2\nchanged3\nline4\nline5\nline6\n+tail_diff_line\n";
        state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: ToolCallId::new("c_edit_page").unwrap(),
                tool_name: "edit_file".to_owned(),
                input: json!({
                    "path": "src/lib.rs",
                    "old_text": old,
                    "new_text": new,
                }),
                capability: CapabilityKind::FsWrite,
                reason: "write".to_owned(),
            },
            44,
        );
        let render = |state: &TuiState, h: u16| {
            let Some(ActiveOverlay::Approval(app)) = &state.overlay else {
                panic!("expected pending approval");
            };
            let area = Rect::new(0, 0, 44, h);
            let mut buf = Buffer::empty(area);
            app.render(area, &mut buf, &state.theme, false);
            buf.content()
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
        };

        let first = render(&state, 8);
        assert!(first.contains("PgUp/PgDn"));
        assert!(!first.contains("Ctrl+O to expand"));
        let mut saw_tail = false;
        for _ in 0..5 {
            state.handle_key(key(KeyCode::PageDown), 44, 20);
            let page = render(&state, 8);
            assert!(!page.contains("Ctrl+O to expand"));
            if page.contains("+tail_diff_line") {
                saw_tail = true;
                break;
            }
        }
        assert!(saw_tail, "PgDn did not reach edit diff tail");

        // 进入拒绝理由编辑后仍可按 PgUp 翻回前页；若高度仅够显示头/原因且 0 行预览则不显示分页提示
        state.handle_key(key(KeyCode::Char('r')), 44, 20);
        let before_reason_pgup = render(&state, 8);
        state.handle_key(key(KeyCode::PageUp), 44, 20);
        assert_ne!(render(&state, 8), before_reason_pgup);
        let zero_preview = render(&state, 6);
        assert!(!zero_preview.contains("PgUp/PgDn"));
    }

    #[test]
    fn bidi_shell_escape_and_fallback_tool_paging_work() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut state = test_state();
        let tid = TurnId::new();
        let render = |state: &TuiState, w: u16, h: u16| {
            let Some(ActiveOverlay::Approval(app)) = &state.overlay else {
                panic!("expected pending approval");
            };
            let area = Rect::new(0, 0, w, h);
            let mut buf = Buffer::empty(area);
            app.render(area, &mut buf, &state.theme, false);
            buf.content()
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
        };

        // 含 BiDi RLO 字符的 shell_exec 在预览中被转义，不会原样透传视觉欺骗符
        state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: ToolCallId::new("c_bidi").unwrap(),
                tool_name: "shell_exec".to_owned(),
                input: json!({
                    "command": "echo \u{202e}evil",
                    "cwd": "dir\u{202e}sub",
                }),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            60,
        );
        let bidi_rendered = render(&state, 60, 10);
        assert!(bidi_rendered.contains("\\u{202e}"));
        assert!(!bidi_rendered.contains('\u{202e}'));

        // 非 shell / 非 edit 的通用工具大入参也支持 PgDn 翻页
        state.handle_key(key(KeyCode::Char('n')), 60, 20);
        state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: ToolCallId::new("c_write").unwrap(),
                tool_name: "write_file".to_owned(),
                input: json!({
                    "path": "a.txt",
                    "a": 1,
                    "b": 2,
                    "c": 3,
                    "d": 4,
                    "e": 5,
                    "tail_key": "tail_value",
                }),
                capability: CapabilityKind::FsWrite,
                reason: "write".to_owned(),
            },
            44,
        );
        let first_write = render(&state, 44, 8);
        assert!(first_write.contains("PgUp/PgDn"));
        let mut saw_write_tail = false;
        for _ in 0..5 {
            state.handle_key(key(KeyCode::PageDown), 44, 20);
            if render(&state, 44, 8).contains("tail_value") {
                saw_write_tail = true;
                break;
            }
        }
        assert!(saw_write_tail, "PgDn did not reach write_file JSON tail");
    }

    #[test]
    fn approval_ignores_ctrl_letter_shortcuts_and_ctrl_o_stays_inline() {
        let mut state = test_state();
        let tid = TurnId::new();
        let cid = ToolCallId::new("c_alt").unwrap();

        // 已移除 Ctrl+O 全屏检查器，按 Ctrl+O 不会切换 Alt-Screen
        let ctrl_o_actions = state.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            100,
            30,
        );
        assert_eq!(ctrl_o_actions, Vec::new());
        assert!(!state.is_alt_screen());

        let app_actions = state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: cid.clone(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "ls"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            100,
        );
        assert!(!state.is_alt_screen());
        assert_eq!(app_actions, [] as [TuiAction; 0]);
        assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

        // Ctrl/Alt 修饰单字母不得误触审批决策
        assert_eq!(
            state.handle_key(
                KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
                100,
                30
            ),
            Vec::new(),
        );
        assert_eq!(
            state.handle_key(
                KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
                100,
                30
            ),
            Vec::new(),
        );
        assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

        // 普通单字母正常拒绝关闭
        let deny = state.handle_key(key(KeyCode::Char('n')), 100, 30);
        assert_eq!(
            deny,
            vec![TuiAction::ApprovalResponse {
                call_id: cid,
                decision: ApprovalDecision::Deny {
                    reason: Some("denied by user in TUI prompt".to_owned()),
                },
                switch_to_auto_edit: false,
            }]
        );
        assert!(state.overlay.is_none());

        // Help 面板同样忽略 Ctrl+Q / Ctrl+J，普通 q 可关闭
        state.apply_tui_event(TuiEvent::OpenHelp, 100);
        state.handle_key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            100,
            30,
        );
        state.handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            100,
            30,
        );
        assert!(matches!(
            state.overlay,
            Some(ActiveOverlay::Help { scroll: 0 })
        ));
        state.handle_key(key(KeyCode::Char('q')), 100, 30);
        assert!(state.overlay.is_none());
    }

    #[test]
    fn keyless_onboarding_setup_card_and_auth_overlay_work() {
        let mut state = test_state();
        state.session.provider_ready = false;
        state.session.api_key_status = "missing".to_owned();

        // 1. 无密钥状态下渲染底部视口与 SetupCard 不溢出，包含明确引导徽标
        state.apply_tui_event(
            TuiEvent::ShowSetupCard {
                title: "Setup Required".to_owned(),
                items: vec![("auth".to_owned(), "Run /login to configure key".to_owned())],
                hint: "Tip: type /login".to_owned(),
            },
            60,
        );
        let scrollback_text: String = state
            .take_pending_scrollback()
            .into_iter()
            .map(|l| {
                l.spans
                    .into_iter()
                    .map(|s| s.content.into_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(scrollback_text.contains("Setup Required"));

        let mut term = InlineTerminal::new(TestSurface::new(96, 20)).unwrap();
        let desired = desired_viewport_height(&state, 96, 20);
        term.sync_inline_frame(&[], desired, |area, buf| {
            render_inline_viewport(&state, area, 20, buf)
        })
        .unwrap();
        let composer = term.surface().row_text(desired - 3);
        let footer = term.surface().row_text(desired - 1);
        assert!(composer.contains("Press Enter to connect"), "{composer}");
        assert!(footer.contains("No API key"), "{footer}");
        assert!(!footer.contains("/help"), "{footer}");
        assert!(!footer.contains("/login") && !footer.contains("/doctor"));
        assert_eq!(
            state.handle_key(key(KeyCode::Enter), 96, 20),
            vec![TuiAction::OpenAuthForProvider(None)]
        );
    }

    #[test]
    fn auth_form_keeps_all_fields_visible_and_accepts_custom_url_and_key() {
        let mut state = test_state();
        let providers = vec![
            ProviderAuthItem {
                provider_id: "anthropic".to_owned(),
                display_name: "Anthropic".to_owned(),
                default_env_var: "ANTHROPIC_API_KEY".to_owned(),
                default_base_url: Some("https://api.anthropic.com".to_owned()),
                protocol: WireProtocol::AnthropicMessages,
                is_active: true,
                status_label: "not configured".to_owned(),
                has_saved_key: false,
                has_env_key: false,
                saved_base_url: None,
                is_custom_entry: false,
            },
            ProviderAuthItem {
                provider_id: "__custom__".to_owned(),
                display_name: "+ Custom OpenAI/Anthropic Gateway".to_owned(),
                default_env_var: "MEDAL_API_KEY".to_owned(),
                default_base_url: None,
                protocol: WireProtocol::OpenAiChat,
                is_active: false,
                status_label: "custom endpoint".to_owned(),
                has_saved_key: false,
                has_env_key: false,
                saved_base_url: None,
                is_custom_entry: true,
            },
        ];
        state.apply_tui_event(
            TuiEvent::OpenAuthOverlay {
                providers,
                focus_provider: None,
            },
            50,
        );
        assert!(matches!(state.overlay, Some(ActiveOverlay::Auth(_))));
        state.handle_key(key(KeyCode::Enter), 50, 24);
        state.handle_paste("sk-ant-api03-test-paste-1234\n");
        state.turn.turn_id = Some(TurnId::new());
        assert_eq!(state.handle_key(key(KeyCode::Enter), 50, 24), Vec::new());
        state.turn.turn_id = None;
        state.compacting = true;
        assert_eq!(state.handle_key(key(KeyCode::Enter), 50, 24), Vec::new());
        state.compacting = false;
        let save_acts = state.handle_key(key(KeyCode::Enter), 50, 24);
        assert!(matches!(
            save_acts.as_slice(),
            [TuiAction::SaveProviderAuth {
                provider_id,
                api_key: Some(k),
                is_custom: false,
                ..
            }] if provider_id == "anthropic" && k == "sk-ant-api03-test-paste-1234"
        ));

        state.handle_key(key(KeyCode::Esc), 50, 24);
        state.handle_key(key(KeyCode::Down), 50, 24);
        state.handle_key(key(KeyCode::Enter), 50, 24);
        let auth_h = desired_viewport_height(&state, 50, 24);
        let mut narrow_term = InlineTerminal::new(TestSurface::new(50, 24)).unwrap();
        narrow_term
            .sync_inline_frame(&[], auth_h, |area, buf| {
                render_inline_viewport(&state, area, 24, buf)
            })
            .unwrap();
        assert_eq!(narrow_term.surface().buffer.area.width, 50);
        assert!(narrow_term.surface().row_text(0).contains("Custom Gateway"));
        assert!(narrow_term.surface().row_text(1).contains("Base URL"));
        assert!(narrow_term.surface().row_text(2).contains("API key"));
        state.handle_paste("https://gateway.invalid/v1\n");
        state.handle_key(key(KeyCode::Tab), 50, 24);
        state.handle_paste("test-secret-value");
        narrow_term
            .sync_inline_frame(&[], auth_h, |area, buf| {
                render_inline_viewport(&state, area, 24, buf)
            })
            .unwrap();
        assert!(
            narrow_term
                .surface()
                .row_text(1)
                .contains("gateway.invalid")
        );
        assert!(narrow_term.surface().row_text(2).contains('•'));
        assert!(!narrow_term.surface().row_text(2).contains("secret"));
        let save = state.handle_key(key(KeyCode::Enter), 50, 24);
        assert!(matches!(save.as_slice(),[TuiAction::SaveProviderAuth {
            base_url:Some(url),api_key:Some(k),is_custom:true,provider_id,..
        }] if url=="https://gateway.invalid/v1" && k=="test-secret-value" && provider_id=="my-gateway"));
        state.handle_key(key(KeyCode::Esc), 50, 24);
        state.handle_key(key(KeyCode::Esc), 50, 24);
        assert!(state.overlay.is_none());
    }

    #[test]
    fn settings_and_doctor_overlays_work() {
        use crate::overlay_doctor::DoctorSeverity;
        use medal_core::CacheTtl;

        let mut state = test_state();
        state.config.read_only = true;
        state.apply_tui_event(
            TuiEvent::OpenSettingsOverlay(SettingsSnapshot {
                model_id: "claude-sonnet-5-6".to_owned(),
                effort: "medium".to_owned(),
                policy_mode: PolicyMode::Plan,
                cache_ttl: CacheTtl::Standard,
                sandbox_enabled: true,
                sandbox_locked: true,
                read_only: true,
                load_project_memory: true,
                show_live_thinking: false,
                max_tokens: 16384,
                max_turn_steps: 32,
                base_url: None,
                has_project_config: false,
                trust_project_config: false,
                fullscreen: false,
                mouse_scroll: true,
                markdown_line_numbers: true,
                config_path: "~/.medal/config.toml".to_owned(),
                api_key_summary: "missing".to_owned(),
            }),
            80,
        );
        state.handle_key(key(KeyCode::Down), 80, 24);
        let effort_act = state.handle_key(key(KeyCode::Char(' ')), 80, 24);
        assert_eq!(
            effort_act,
            vec![TuiAction::UpdateSetting {
                key: "effort".to_owned(),
                value: "high".to_owned(),
            }]
        );
        state.handle_key(key(KeyCode::Esc), 80, 24);
        assert!(state.overlay.is_none());

        state.apply_tui_event(
            TuiEvent::OpenDoctorOverlay(vec![DoctorCheckItem {
                id: "auth_file".to_owned(),
                title: "auth store".to_owned(),
                severity: DoctorSeverity::Warn,
                summary: "permissive 0644".to_owned(),
                detail: "fix to 0600".to_owned(),
                repair_id: Some("fix_auth_permissions".to_owned()),
                repair_label: Some("Chmod 0600".to_owned()),
                safe_auto_fix: true,
            }]),
            80,
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char('f')), 80, 24),
            vec![TuiAction::RunDoctorRepair {
                repair_id: "fix_auth_permissions".to_owned(),
            }]
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char('a')), 80, 24),
            vec![TuiAction::RunDoctorRepairAll]
        );
        state.handle_key(key(KeyCode::Esc), 80, 24);
        assert!(state.overlay.is_none());
    }

    #[test]
    fn gateway_picker_keeps_provider_for_duplicate_ids_after_refresh() {
        let mut state = test_state();
        let mut gateway = state.models[0].clone();
        gateway.provider_id = "my-gateway".to_owned();
        let expected = format!("my-gateway/{}", gateway.model_id);
        state.models.push(gateway.clone());
        let mut mp = ModelPickerState::new(state.models.clone());
        mp.discovered = Some((gateway.provider_id, [gateway.model_id].into()));
        mp.refilter();
        state.models.reverse();
        mp.refresh_models(state.models.clone());
        assert_eq!(mp.picker.filtered.len(), 1);
        state.overlay = Some(ActiveOverlay::ModelPicker(mp));
        assert_eq!(
            state.handle_key(key(KeyCode::Enter), 80, 24),
            vec![TuiAction::SwitchModel(expected)]
        );
    }

    #[test]
    fn upgraded_model_and_session_pickers_work() {
        let mut state = test_state();
        state.models.push(ModelOption {
            provider_id: "openai".to_owned(),
            model_id: "gpt-6.3-astra".to_owned(),
            display_name: "GPT-6.3 Astra".to_owned(),
            protocol: WireProtocol::OpenAiResponses,
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            input_per_mtok: Some(8.0),
            output_per_mtok: Some(40.0),
            auth_ready: false,
            auth_tag: Some("no key".to_owned()),
        });

        state.apply_tui_event(TuiEvent::OpenModelPicker, 80);
        {
            let Some(ActiveOverlay::ModelPicker(ref mp)) = state.overlay else {
                panic!("expected model picker");
            };
            assert!(mp.ready_only);
            assert_eq!(mp.picker.filtered.len(), 1);
            assert_eq!(mp.picker.selected_item().unwrap().provider_id, "anthropic");
        }
        // Pressing Tab must not expose unauthenticated models in /model
        state.handle_key(key(KeyCode::Tab), 80, 24);
        let Some(ActiveOverlay::ModelPicker(ref mp)) = state.overlay else {
            panic!("expected model picker");
        };
        assert!(mp.ready_only);
        assert_eq!(mp.picker.filtered.len(), 1);
        let k_act = state.handle_key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
            80,
            24,
        );
        assert_eq!(
            k_act,
            vec![TuiAction::OpenAuthForProvider(Some("anthropic".to_owned()))]
        );

        let s1 = SessionId::new();
        let s2 = SessionId::new();
        state.apply_tui_event(
            TuiEvent::OpenSessionPicker(vec![
                SessionOption {
                    id: s1,
                    model: "claude-sonnet-5-6".to_owned(),
                    title: Some("active".to_owned()),
                    workspace_root: Some("/tmp/medal".to_owned()),
                    entry_count: 2,
                    updated_at_ms: 20,
                    is_current: true,
                },
                SessionOption {
                    id: s2,
                    model: "gpt-6.3-astra".to_owned(),
                    title: Some("old".to_owned()),
                    workspace_root: Some("/tmp/medal".to_owned()),
                    entry_count: 4,
                    updated_at_ms: 10,
                    is_current: false,
                },
            ]),
            80,
        );
        state.handle_key(key(KeyCode::Down), 80, 24);
        state.handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            80,
            24,
        );
        state.handle_key(key(KeyCode::Char('2')), 80, 24);
        let ren_act = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(
            ren_act,
            vec![TuiAction::RenameSession {
                session_id: s2,
                title: "old2".to_owned(),
            }]
        );
        state.handle_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            80,
            24,
        );
        let del_act = state.handle_key(key(KeyCode::Char('y')), 80, 24);
        assert_eq!(del_act, vec![TuiAction::DeleteSession(s2)]);
    }

    #[test]
    fn provider_enter_preserves_exact_matches_and_never_guesses_logout_target() {
        let mut state = test_state();
        for name in ["login", "logout"] {
            state.commands.push(SlashCommandItem {
                name: name.to_owned(),
                aliases: Vec::new(),
                category: "Model".to_owned(),
                arg_hint: Some("[provider]".to_owned()),
                summary: String::new(),
                completer: SlashCompleterKind::ProviderId,
            });
        }
        state.providers = vec!["myopenai".to_owned(), "openai".to_owned()];
        for (name, args, expected_top) in [
            ("login", "openai", "openai"),
            ("logout", "openai", "openai"),
            ("logout", "open", "openai"),
            ("logout", "my", "myopenai"),
            ("logout", "", "myopenai"),
        ] {
            state.handle_paste(&format!("/{name} {args}"));
            assert_eq!(
                state.autocomplete.current().unwrap().replacement,
                expected_top
            );
            assert_eq!(
                state.handle_key(key(KeyCode::Enter), 80, 24),
                vec![TuiAction::ExecuteSlash {
                    name: name.to_owned(),
                    args: args.to_owned()
                }]
            );
        }
    }

    #[test]
    fn runtime_writes_require_idle_but_display_changes_do_not() {
        assert!(requires_idle_runtime(&TuiAction::RemoveProviderAuth {
            provider_id: "openai".into()
        }));
        for (key, blocked) in [
            ("cache_ttl", true),
            ("base_url", true),
            ("fullscreen", false),
        ] {
            assert_eq!(
                requires_idle_runtime(&TuiAction::UpdateSetting {
                    key: key.into(),
                    value: String::new()
                }),
                blocked
            );
        }
    }

    #[test]
    fn non_tab_enter_completion_works_across_commands_and_args() {
        let mut state = test_state();
        state.commands.extend([
            SlashCommandItem {
                name: "mode".to_owned(),
                aliases: Vec::new(),
                category: "Mode".to_owned(),
                arg_hint: Some("[mode]".to_owned()),
                summary: "Switch policy mode".to_owned(),
                completer: SlashCompleterKind::PolicyMode,
            },
            SlashCommandItem {
                name: "exit".to_owned(),
                aliases: vec!["q".to_owned()],
                category: "General".to_owned(),
                arg_hint: None,
                summary: "Exit".to_owned(),
                completer: SlashCompleterKind::None,
            },
            SlashCommandItem {
                name: "review".to_owned(),
                aliases: Vec::new(),
                category: "Workflow".to_owned(),
                arg_hint: Some("[flag]".to_owned()),
                summary: "Code review".to_owned(),
                completer: SlashCompleterKind::ReviewFlag,
            },
        ]);
        state.files = FileIndex {
            files: vec!["src/lib.rs".to_owned()],
            ready: true,
        };

        // 1. Typing /mo + Enter completes `/mode ` and opens arg candidates without submitting
        for c in "/mo".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        assert!(state.autocomplete.visible);
        let step1 = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(step1, Vec::new());
        assert_eq!(state.composer.text(), "/mode ");
        assert!(state.autocomplete.visible);
        assert_eq!(state.autocomplete.kind, AutocompleteKind::SlashArg);

        // Moving with Down + Enter directly submits `/mode plan`
        state.handle_key(key(KeyCode::Down), 80, 24);
        let step2 = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(
            step2,
            vec![TuiAction::ExecuteSlash {
                name: "mode".to_owned(),
                args: "plan".to_owned(),
            }]
        );
        assert_eq!(state.composer.text(), "");

        // 2. Typing exact command `/mode` + Enter (without navigating) submits `/mode`
        for c in "/mode".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        let exact = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(
            exact,
            vec![TuiAction::ExecuteSlash {
                name: "mode".to_owned(),
                args: String::new(),
            }]
        );

        // 3. Typing `/ex` + Enter completes & submits zero-arg `/exit` immediately
        for c in "/ex".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        let zero_arg = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(
            zero_arg,
            vec![TuiAction::ExecuteSlash {
                name: "exit".to_owned(),
                args: String::new(),
            }]
        );

        // 4. Multi-step `continues_input` arg (`--base`) inserts `--base ` without submitting
        for c in "/review ".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        state.handle_key(key(KeyCode::Down), 80, 24);
        let cont = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(cont, Vec::new());
        assert_eq!(state.composer.text(), "/review --base ");
    }

    #[test]
    fn busy_slash_commands_never_queue_for_steer_or_followup() {
        let mut state = test_state();
        state.commands.push(SlashCommandItem {
            name: "mode".to_owned(),
            aliases: Vec::new(),
            category: "Mode".to_owned(),
            arg_hint: Some("[mode]".to_owned()),
            summary: "Switch policy mode".to_owned(),
            completer: SlashCompleterKind::PolicyMode,
        });
        state.apply_agent_event(
            AgentEvent::TurnStarted {
                turn_id: TurnId::new(),
            },
            80,
        );
        for c in "/mode plan".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        let busy_alt = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), 80, 24);
        assert_eq!(
            busy_alt,
            vec![TuiAction::ExecuteSlash {
                name: "mode".to_owned(),
                args: "plan".to_owned(),
            }]
        );
        assert_eq!(state.follow_up_queue.len(), 0);
        assert_eq!(state.steer_sent_count, 0);

        for c in "/mode".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        let busy_enter = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(
            busy_enter,
            vec![TuiAction::ExecuteSlash {
                name: "mode".to_owned(),
                args: String::new(),
            }]
        );
        assert_eq!(state.steer_sent_count, 0);

        // Normal prompt while busy STILL goes to Steer / follow_up_queue
        for c in "adjust".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        let steer = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(steer, vec![TuiAction::Steer("adjust".to_owned())]);
    }

    #[test]
    fn quick_select_fullscreen_mouse_ctrl_o_and_approval_preserve_mode() {
        use crate::popup::QuickSelectItem;
        use crossterm::event::{MouseEvent, MouseEventKind};

        let mut state = test_state();
        let _ = state.take_pending_scrollback();

        // 1. QuickSelect applies unlocked item and blocks locked item
        state.apply_tui_event(
            TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new(
                "Policy Mode",
                "mode",
                vec![
                    QuickSelectItem {
                        value: "standard".to_owned(),
                        label: "standard".to_owned(),
                        description: "locked demo".to_owned(),
                        is_active: false,
                        locked: true,
                    },
                    QuickSelectItem {
                        value: "plan".to_owned(),
                        label: "plan".to_owned(),
                        description: "allowed".to_owned(),
                        is_active: true,
                        locked: false,
                    },
                ],
            )),
            80,
        );
        state.handle_key(key(KeyCode::Up), 80, 24);
        let locked_acts = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(locked_acts, Vec::new());
        assert!(matches!(state.overlay, Some(ActiveOverlay::QuickSelect(_))));
        assert_ne!(state.take_pending_scrollback(), Vec::new());
        state.handle_key(key(KeyCode::Esc), 80, 24);
        assert!(state.overlay.is_none());

        // 2. Fullscreen entry, mouse scroll, approval stays in Fullscreen
        let enter_fs = state.enter_fullscreen();
        assert_eq!(
            enter_fs,
            vec![TuiAction::EnterFullscreen {
                mouse_capture: true
            }]
        );
        assert!(state.is_fullscreen());
        state.fullscreen.last_total_lines = 40;
        state.fullscreen.last_pane_height = 10;
        assert!(state.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            80,
            24,
        ));
        assert!(!state.fullscreen.follow_tail);

        // Ctrl+O no longer switches into alt-screen viewer
        assert_eq!(
            state.handle_key(
                KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
                80,
                24,
            ),
            Vec::new()
        );
        assert!(state.is_fullscreen());

        // ApprovalRequested keeps ScreenMode::Fullscreen intact
        let app_acts = state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: TurnId::new(),
                call_id: ToolCallId::new("c_fs").unwrap(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "ls"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            80,
        );
        assert!(state.is_fullscreen());
        assert_eq!(app_acts, Vec::new());
        assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

        // Incremental entry added in Fullscreen flushes to Inline scrollback ONLY upon leave_fullscreen
        state.transcript.push(TranscriptEntry::Notice {
            text: "added while fullscreen".to_owned(),
            is_error: false,
        });
        let leave_fs = state.leave_fullscreen(80);
        assert_eq!(leave_fs, vec![TuiAction::LeaveFullscreen]);
        assert!(!state.is_fullscreen());
        let flushed = state.take_pending_scrollback();
        let text: String = flushed
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(text.contains("added while fullscreen"));
    }

    #[test]
    fn non_navigated_trailing_space_slash_submits_empty_or_exact_args() {
        let mut state = test_state();
        state.commands.extend([
            SlashCommandItem {
                name: "export".to_owned(),
                aliases: Vec::new(),
                category: "Session".to_owned(),
                arg_hint: Some("[path]".to_owned()),
                summary: "Export session".to_owned(),
                completer: SlashCompleterKind::FilePath,
            },
            SlashCommandItem {
                name: "mode".to_owned(),
                aliases: Vec::new(),
                category: "Mode".to_owned(),
                arg_hint: Some("[mode]".to_owned()),
                summary: "Switch policy mode".to_owned(),
                completer: SlashCompleterKind::PolicyMode,
            },
            SlashCommandItem {
                name: "diff".to_owned(),
                aliases: Vec::new(),
                category: "Git".to_owned(),
                arg_hint: Some("[target]".to_owned()),
                summary: "Show git diff".to_owned(),
                completer: SlashCompleterKind::None,
            },
        ]);
        state.files = FileIndex {
            files: vec!["Cargo.toml".to_owned()],
            ready: true,
        };

        for (typed, expected_cmd, expected_args) in [
            ("/export ", "export", ""),
            ("/mode ", "mode", ""),
            ("/diff main", "diff", "main"),
        ] {
            for c in typed.chars() {
                state.handle_key(key(KeyCode::Char(c)), 80, 24);
            }
            let acts = state.handle_key(key(KeyCode::Enter), 80, 24);
            assert_eq!(
                acts,
                vec![TuiAction::ExecuteSlash {
                    name: expected_cmd.to_owned(),
                    args: expected_args.to_owned(),
                }]
            );
        }
    }

    #[test]
    fn quick_select_scrolls_selected_item_into_view_on_short_height() {
        use crate::popup::QuickSelectItem;
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let items: Vec<QuickSelectItem> = (0..12)
            .map(|i| QuickSelectItem {
                value: format!("item-{i}"),
                label: format!("option-{i:02}"),
                description: format!("desc {i}"),
                is_active: i == 0,
                locked: false,
            })
            .collect();
        let mut state = test_state();
        state.apply_tui_event(
            TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new("Items", "mode", items)),
            60,
        );
        for _ in 0..9 {
            state.handle_key(key(KeyCode::Down), 60, 12);
        }
        let Some(ActiveOverlay::QuickSelect(ref qs)) = state.overlay else {
            panic!("expected QuickSelect overlay");
        };
        assert_eq!(qs.selected, 9);
        let area = Rect::new(0, 0, 50, 6);
        let mut buf = Buffer::empty(area);
        qs.render(area, &mut buf, &state.theme);
        let rendered: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("option-09"), "{rendered}");
    }

    #[test]
    fn approval_interrupting_overlay_arms_hotkeys_after_grace_ticks() {
        use crate::ProviderAuthItem;

        let mut state = test_state();
        state.apply_tui_event(
            TuiEvent::OpenAuthOverlay {
                providers: vec![ProviderAuthItem {
                    provider_id: "anthropic".to_owned(),
                    display_name: "Anthropic".to_owned(),
                    default_env_var: "ANTHROPIC_API_KEY".to_owned(),
                    default_base_url: None,
                    protocol: WireProtocol::AnthropicMessages,
                    is_active: true,
                    status_label: "not configured".to_owned(),
                    has_saved_key: false,
                    has_env_key: false,
                    saved_base_url: None,
                    is_custom_entry: false,
                }],
                focus_provider: None,
            },
            80,
        );
        let cid = ToolCallId::new("c_guard").unwrap();
        state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: TurnId::new(),
                call_id: cid.clone(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "echo hi"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            80,
        );
        let Some(ActiveOverlay::Approval(ref app)) = state.overlay else {
            panic!("expected Approval overlay");
        };
        assert_eq!(app.selected, 3);
        let armed_after = app.hotkeys_armed_after_tick;
        assert!(armed_after > state.tick_count);

        for code in [
            KeyCode::Char('y'),
            KeyCode::Char('s'),
            KeyCode::Char('e'),
            KeyCode::Enter,
        ] {
            assert_eq!(state.handle_key(key(code), 80, 24), Vec::new());
            assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));
        }

        while state.tick_count < armed_after {
            state.tick();
        }
        let approved = state.handle_key(key(KeyCode::Char('y')), 80, 24);
        assert_eq!(
            approved,
            vec![TuiAction::ApprovalResponse {
                call_id: cid,
                decision: ApprovalDecision::ApproveOnce,
                switch_to_auto_edit: false,
            }]
        );
    }

    #[test]
    fn backslash_and_idle_alt_enter_support_multiline_slash_input() {
        let mut state = test_state();
        for c in "/echo foo\\".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        assert_eq!(state.handle_key(key(KeyCode::Enter), 80, 24), Vec::new());
        for c in "bar".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        assert_eq!(state.composer.text(), "/echo foo\nbar");

        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), 80, 24),
            Vec::new()
        );
        for c in "baz".chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        assert_eq!(state.composer.text(), "/echo foo\nbar\nbaz");

        let submitted = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(
            submitted,
            vec![TuiAction::ExecuteSlash {
                name: "echo".to_owned(),
                args: "foo\nbar\nbaz".to_owned(),
            }]
        );
    }

    #[test]
    fn model_picker_and_settings_strip_long_vendor_prefix_but_preserve_switch_action() {
        use medal_core::CacheTtl;
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut state = test_state();
        state.models = vec![ModelOption {
            provider_id: "openrouter".to_owned(),
            model_id: "workbuddy-ai/deepseek-v4.1-flash".to_owned(),
            display_name: "DeepSeek V4.1 Flash".to_owned(),
            protocol: WireProtocol::OpenAiChat,
            context_window: 128_000,
            max_output_tokens: 8_192,
            supports_thinking: true,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: true,
            auth_tag: None,
        }];
        state.apply_tui_event(TuiEvent::OpenModelPicker, 46);
        let h = desired_viewport_height(&state, 46, 20);
        let area = Rect::new(0, 0, 46, h);
        let mut buf = Buffer::empty(area);
        render_inline_viewport(&state, area, 20, &mut buf);
        let rendered: String = (0..h)
            .map(|y| {
                (0..46)
                    .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("deepseek-v4.1-flash"), "{rendered}");
        assert!(!rendered.contains("workbuddy-ai/"), "{rendered}");

        let switch_act = state.handle_key(key(KeyCode::Enter), 46, 20);
        assert_eq!(
            switch_act,
            vec![TuiAction::SwitchModel(
                "openrouter/workbuddy-ai/deepseek-v4.1-flash".to_owned()
            )]
        );

        state.apply_tui_event(
            TuiEvent::OpenSettingsOverlay(SettingsSnapshot {
                model_id: "workbuddy-ai/deepseek-v4.1-flash".to_owned(),
                effort: "medium".to_owned(),
                policy_mode: PolicyMode::Standard,
                cache_ttl: CacheTtl::Standard,
                sandbox_enabled: true,
                sandbox_locked: false,
                read_only: false,
                load_project_memory: true,
                show_live_thinking: false,
                max_tokens: 16384,
                max_turn_steps: 32,
                base_url: None,
                has_project_config: false,
                trust_project_config: false,
                fullscreen: false,
                mouse_scroll: true,
                markdown_line_numbers: true,
                config_path: "~/.medal/config.toml".to_owned(),
                api_key_summary: "configured".to_owned(),
            }),
            50,
        );
        let sh = desired_viewport_height(&state, 50, 20);
        let s_area = Rect::new(0, 0, 50, sh);
        let mut s_buf = Buffer::empty(s_area);
        render_inline_viewport(&state, s_area, 20, &mut s_buf);
        let s_rendered: String = (0..sh)
            .map(|y| {
                (0..50)
                    .filter_map(|x| s_buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(s_rendered.contains("deepseek-v4.1-flash ▸"), "{s_rendered}");
        assert!(!s_rendered.contains("workbuddy-ai/"), "{s_rendered}");
    }

    #[test]
    fn user_question_overlay_and_todo_strip_render_and_dispatch() {
        let mut st = test_state();
        let tid = TurnId::new();
        let cid = ToolCallId::new("ask_1").unwrap();

        st.apply_agent_event(
            AgentEvent::TodoListUpdated {
                items: vec![
                    TodoItem {
                        id: "1".to_owned(),
                        content: "Inspect files".to_owned(),
                        status: medal_protocol::TodoStatus::Completed,
                    },
                    TodoItem {
                        id: "2".to_owned(),
                        content: "Implement feature".to_owned(),
                        status: medal_protocol::TodoStatus::InProgress,
                    },
                ],
            },
            80,
        );
        let h_active = desired_viewport_height(&st, 80, 24);
        let area = ratatui::layout::Rect::new(0, 0, 80, h_active);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let _ = render_inline_viewport(&st, area, 24, &mut buf);
        let rendered: String = buf
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(rendered.contains("Tasks 1/2"), "{rendered}");
        assert!(rendered.contains("Implement feature"), "{rendered}");

        st.apply_agent_event(
            AgentEvent::UserQuestionRequested {
                turn_id: tid,
                call_id: cid.clone(),
                request: UserQuestionRequest {
                    question: "Use SQLite?".to_owned(),
                    options: vec![medal_protocol::UserQuestionOption {
                        label: "Yes".to_owned(),
                        description: None,
                    }],
                    multi_select: false,
                    allow_freeform: true,
                },
            },
            80,
        );
        assert!(matches!(st.overlay, Some(ActiveOverlay::UserQuestion(_))));
        let acts = st.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 80, 24);
        assert_eq!(acts.len(), 1);
        assert!(matches!(
            &acts[0],
            TuiAction::AnswerUserQuestion { call_id, response }
                if call_id == &cid && response.selected_options == vec!["Yes"]
        ));
        assert!(st.overlay.is_none());
    }

    #[test]
    fn shell_approval_uses_scoped_pattern_and_blocks_session_for_compound_commands() {
        let mut st = test_state();
        let tid = TurnId::new();
        let simple_id = ToolCallId::new("call_simple_shell").unwrap();
        st.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: simple_id.clone(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "pytest -q tests/"}),
                capability: CapabilityKind::ProcessExec,
                reason: "run tests".to_owned(),
            },
            100,
        );
        let acts = st.handle_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            100,
            24,
        );
        assert_eq!(
            acts,
            vec![TuiAction::ApprovalResponse {
                call_id: simple_id,
                decision: ApprovalDecision::ApprovePatternForSession {
                    pattern: "pytest *".to_owned(),
                },
                switch_to_auto_edit: false,
            }]
        );

        let compound_id = ToolCallId::new("call_compound_shell").unwrap();
        st.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: compound_id,
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "pytest && echo done"}),
                capability: CapabilityKind::ProcessExec,
                reason: "compound".to_owned(),
            },
            100,
        );
        let blocked = st.handle_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            100,
            24,
        );
        assert_eq!(blocked, [] as [TuiAction; 0]);
        assert!(matches!(st.overlay, Some(ActiveOverlay::Approval(_))));
    }

    #[test]
    fn streaming_tool_call_delta_progress_ring_and_phase_status_strip_work() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut st = test_state();
        let tid = TurnId::new();
        let cid = ToolCallId::new("call_stream_1").unwrap();
        st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
        assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::Connecting);

        st.apply_agent_event(
            AgentEvent::ModelThinkingDelta {
                turn_id: tid,
                delta: "planning step".to_owned(),
            },
            80,
        );
        assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::Thinking);

        st.apply_agent_event(
            AgentEvent::ModelToolCallDelta {
                turn_id: tid,
                call_id: cid.clone(),
                name: Some("edit_file".to_owned()),
                args_delta: r#"{"path":"crates/medal-tui/src/state.rs","old_text":"a"}"#.to_owned(),
            },
            80,
        );
        assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::PreparingTool);
        assert_eq!(st.turn.streaming_tool_calls.len(), 1);
        assert_eq!(
            st.turn.streaming_tool_calls[0].display_header(),
            "Edit(crates/medal-tui/src/state.rs)"
        );

        let area = Rect::new(0, 0, 80, 10);
        let mut buf = Buffer::empty(area);
        render_inline_viewport(&st, area, 24, &mut buf);
        let preparing_text: String = buf
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(
            preparing_text.contains("Preparing Edit(crates/medal-tui/src/state.rs)"),
            "{preparing_text}"
        );

        // ToolStarted 接管并清理 streaming_tool_calls，ToolProgress 维护多行环形缓冲
        st.apply_agent_event(
            AgentEvent::ToolStarted {
                turn_id: tid,
                call_id: cid.clone(),
                tool_name: "shell_exec".to_owned(),
                input: Some(json!({"command": "cargo test"})),
            },
            80,
        );
        assert!(st.turn.streaming_tool_calls.is_empty());
        assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::RunningTools);

        for i in 1..=5 {
            st.apply_agent_event(
                AgentEvent::ToolProgress {
                    turn_id: tid,
                    call_id: cid.clone(),
                    message: format!("progress line {i}"),
                },
                80,
            );
        }
        assert_eq!(st.turn.active_tools[0].progress_lines.len(), 5);
        assert_eq!(st.turn.active_tools[0].total_progress_lines, 5);

        let mut run_buf = Buffer::empty(area);
        render_inline_viewport(&st, area, 24, &mut run_buf);
        let run_text: String = run_buf
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(run_text.contains("progress line 5"), "{run_text}");
        assert!(run_text.contains("+2 earlier line(s)"), "{run_text}");
    }

    #[test]
    fn approval_mouse_click_and_scroll_dispatch_decision_cleanly() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut st = test_state();
        let cid = ToolCallId::new("c_mouse_app").unwrap();
        st.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: TurnId::new(),
                call_id: cid.clone(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "echo line1\necho line2\necho line3"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            80,
        );
        if let Some(ActiveOverlay::Approval(app)) = &st.overlay {
            let area = Rect::new(0, 0, 72, 13);
            let mut buf = Buffer::empty(area);
            app.render(area, &mut buf, &st.theme, false);
        }
        // Inline 模式下忽略鼠标点击（避免相对坐标误点审批）
        let (inline_changed, inline_acts) = st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 6,
                row: 8,
                modifiers: KeyModifiers::NONE,
            },
            72,
            24,
        );
        assert!(!inline_changed);
        assert_eq!(inline_acts, [] as [TuiAction; 0]);
        assert!(st.overlay.is_some());

        // Fullscreen + mouse_scroll_enabled 下点击选项正常触发审批决策
        st.screen_mode = ScreenMode::Fullscreen;
        let (changed, acts) = st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 6,
                row: 8,
                modifiers: KeyModifiers::NONE,
            },
            72,
            24,
        );
        assert!(changed);
        assert_eq!(
            acts,
            vec![TuiAction::ApprovalResponse {
                call_id: cid,
                decision: ApprovalDecision::ApproveOnce,
                switch_to_auto_edit: false,
            }]
        );
        assert!(st.overlay.is_none());
    }

    #[test]
    fn round1_review_regressions_clock_json_hint_and_mouse_restore() {
        // 1. advance_clock 在大跨度休眠 delta_ms 下 O(1) 完成且不挂死
        let mut st = test_state();
        assert!(st.advance_clock(86_400_000));
        assert_eq!(st.tick_count, 1_080_000);
        assert_eq!(st.elapsed_ms, 86_400_000);

        // 2. partial JSON 跳过值内转义的 \"path\"，并在引号闭合后继续补全截断提示
        let mut call = StreamingToolCallState::new("c1".to_owned(), "edit_file".to_owned(), 0);
        call.append_args(
            r#"{"old_text":"update \"path\" here","new_text":"not a path","path":"crates/medal-tui/src/"#,
        );
        assert_eq!(call.preview_hint.as_deref(), Some("crates/medal-tui/src/"));
        call.append_args(r#"state.rs"}"#);
        assert_eq!(
            call.preview_hint.as_deref(),
            Some("crates/medal-tui/src/state.rs")
        );
    }

    #[test]
    fn denied_or_blocked_tool_clears_streaming_call_and_preserves_markdown_order() {
        let mut st = test_state();
        let tid = TurnId::new();
        let cid = ToolCallId::new("call_denied").unwrap();
        st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
        st.apply_agent_event(
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "Before tool.".to_owned(),
            },
            80,
        );
        st.apply_agent_event(
            AgentEvent::ModelToolCallDelta {
                turn_id: tid,
                call_id: cid.clone(),
                name: Some("shell_exec".to_owned()),
                args_delta: r#"{"command":"rm -rf tmp"}"#.to_owned(),
            },
            80,
        );
        assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::PreparingTool);

        // 审批弹窗弹出即应落盘前文并清理流式 Preparing 状态
        st.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: cid.clone(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "rm -rf tmp"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            80,
        );
        assert!(st.turn.streaming_tool_calls.is_empty());

        // 未经 ToolStarted 直接 ToolFinished（如策略拒绝或非法 JSON）也必须保持干净且顺序正确
        let cid2 = ToolCallId::new("call_blocked").unwrap();
        st.apply_agent_event(
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "Second step text.".to_owned(),
            },
            80,
        );
        st.apply_agent_event(
            AgentEvent::ModelToolCallDelta {
                turn_id: tid,
                call_id: cid2.clone(),
                name: Some("unknown_tool".to_owned()),
                args_delta: "{bad".to_owned(),
            },
            80,
        );
        st.apply_agent_event(
            AgentEvent::ToolFinished {
                turn_id: tid,
                call_id: cid2,
                tool_name: "unknown_tool".to_owned(),
                is_error: true,
                output_preview: "unknown tool".to_owned(),
                output: Some("unknown tool".to_owned()),
            },
            80,
        );
        assert!(st.turn.streaming_tool_calls.is_empty());
        assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::Connecting);
        // 后续步骤文本不得拼接到工具之前的 Markdown 中
        st.apply_agent_event(
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "After block.".to_owned(),
            },
            80,
        );
        assert_eq!(st.turn.markdown.full_markdown(), "After block.");
    }

    #[test]
    fn tui_action_debug_redacts_api_keys_in_auth_and_probe_actions() {
        let secret = "sk-live-very-secret-key-1234567890";
        let save = TuiAction::SaveProviderAuth {
            provider_id: "anthropic".to_owned(),
            api_key: Some(secret.to_owned()),
            base_url: Some("https://api.anthropic.com".to_owned()),
            protocol: Some(WireProtocol::AnthropicMessages),
            default_model: None,
            is_custom: false,
        };
        let probe = TuiAction::TestProviderConnection {
            provider_id: "openai".to_owned(),
            api_key: Some(secret.to_owned()),
            base_url: "https://api.openai.com/v1".to_owned(),
            protocol: WireProtocol::OpenAiResponses,
        };

        let save_dbg = format!("{save:?}");
        let probe_dbg = format!("{probe:?}");
        assert!(save_dbg.contains("<redacted>"), "{save_dbg}");
        assert!(!save_dbg.contains(secret), "secret leaked: {save_dbg}");
        assert!(probe_dbg.contains("<redacted>"), "{probe_dbg}");
        assert!(!probe_dbg.contains(secret), "secret leaked: {probe_dbg}");
    }

    #[test]
    fn fatal_agent_error_clears_user_question_overlay() {
        let mut st = test_state();
        let tid = TurnId::new();
        let cid = ToolCallId::new("q1").unwrap();
        st.apply_agent_event(
            AgentEvent::UserQuestionRequested {
                turn_id: tid,
                call_id: cid,
                request: UserQuestionRequest {
                    question: "Pick a target?".to_owned(),
                    options: Vec::new(),
                    multi_select: false,
                    allow_freeform: true,
                },
            },
            80,
        );
        assert!(matches!(st.overlay, Some(ActiveOverlay::UserQuestion(_))));

        // Recoverable error keeps the question open
        st.apply_agent_event(
            AgentEvent::Error {
                turn_id: Some(tid),
                code: medal_protocol::ErrorCode::Provider,
                message: "retrying".to_owned(),
                recoverable: true,
            },
            80,
        );
        assert!(matches!(st.overlay, Some(ActiveOverlay::UserQuestion(_))));

        // Fatal error clears the orphaned UserQuestion overlay cleanly
        st.apply_agent_event(
            AgentEvent::Error {
                turn_id: Some(tid),
                code: medal_protocol::ErrorCode::Provider,
                message: "fatal failure".to_owned(),
                recoverable: false,
            },
            80,
        );
        assert!(st.overlay.is_none());
    }

    #[test]
    fn apply_agent_batch_defers_markdown_flush_to_single_batch_end_flush() {
        let mut st = test_state();
        let _ = st.take_pending_scrollback();
        let tid = TurnId::new();

        let mut events = vec![AgentEvent::TurnStarted { turn_id: tid }];
        for i in 1..=20 {
            events.push(AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: format!("Paragraph {i}.\n\n"),
            });
        }
        assert_eq!(st.md_scrollback_flush_count, 0);
        st.apply_agent_batch(events, 80);
        assert_eq!(
            st.md_scrollback_flush_count, 1,
            "expected exactly 1 batch-end Markdown flush"
        );
        let flushed = st.take_pending_scrollback();
        assert!(!flushed.is_empty());
        assert_eq!(st.md_scrollback_flush_count, 1);

        // Even calling apply_agent_event in a loop defers flush until take_pending_scrollback()
        for i in 21..=35 {
            st.apply_agent_event(
                AgentEvent::ModelTextDelta {
                    turn_id: tid,
                    delta: format!("More {i}.\n\n"),
                },
                80,
            );
        }
        assert_eq!(st.md_scrollback_flush_count, 1);
        let flushed2 = st.take_pending_scrollback();
        assert!(!flushed2.is_empty());
        assert_eq!(st.md_scrollback_flush_count, 2);
    }

    #[test]
    fn ctrl_g_emits_expanded_paste_and_ctrl_y_does_not_emit_duplicate_notice() {
        let mut st = test_state();
        let _ = st.take_pending_scrollback();
        let big = (1..=8)
            .map(|i| format!("draft line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        st.composer.handle_paste(&big);
        let acts = st.handle_key(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            80,
            24,
        );
        assert_eq!(
            acts,
            vec![TuiAction::OpenExternalEditor { initial_text: big }]
        );

        st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: "Assistant reply".to_owned(),
        });
        let copy_acts = st.handle_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            80,
            24,
        );
        assert_eq!(
            copy_acts,
            vec![TuiAction::CopyToClipboard("Assistant reply".to_owned())]
        );
        assert_eq!(st.active_copy_notice(), Some("Copied last reply"));
        assert!(
            st.take_pending_scrollback().is_empty(),
            "Ctrl+Y should surface the lightweight copy toast without spamming scrollback"
        );

        st.apply_tui_event(
            TuiEvent::BackgroundJobsUpdated {
                count: 2,
                summary: Some("2 bg shells".to_owned()),
            },
            80,
        );
        assert_eq!(st.bg_job_count, 2);
        assert_eq!(st.bg_jobs_summary.as_deref(), Some("2 bg shells"));
    }

    #[test]
    fn deferred_markdown_flushes_in_order_before_notices_fatal_errors_and_user_questions() {
        // 1. Scrollback ordering: completed markdown paragraph flushes before subsequent notice in same batch
        let mut st = test_state();
        let _ = st.take_pending_scrollback();
        let tid = TurnId::new();
        st.apply_agent_batch(
            [
                AgentEvent::TurnStarted { turn_id: tid },
                AgentEvent::ModelTextDelta {
                    turn_id: tid,
                    delta: "First paragraph before prune.\n\n".to_owned(),
                },
                AgentEvent::ContextPruned {
                    pruned_count: 1,
                    saved_bytes: 2048,
                    covers_up_to: EntryId::new(),
                },
            ],
            80,
        );
        let lines: Vec<String> = st
            .take_pending_scrollback()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        let md_pos = lines
            .iter()
            .position(|l| l.contains("First paragraph before prune."))
            .expect("markdown paragraph emitted");
        let notice_pos = lines
            .iter()
            .position(|l| l.contains("pruned 1 stale"))
            .expect("prune notice emitted");
        assert!(
            md_pos < notice_pos,
            "markdown must precede later notice in scrollback: {lines:#?}"
        );
    }

    #[test]
    fn fatal_error_and_user_question_flush_pending_thinking_and_markdown() {
        // 1. Fatal error flushes pending thinking & partial markdown before resetting turn
        let mut st_err = test_state();
        let _ = st_err.take_pending_scrollback();
        let tid2 = TurnId::new();
        st_err.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid2 }, 80);
        st_err.apply_agent_event(
            AgentEvent::ModelThinkingDelta {
                turn_id: tid2,
                delta: "reasoning before crash".to_owned(),
            },
            80,
        );
        st_err.apply_agent_event(
            AgentEvent::ModelTextDelta {
                turn_id: tid2,
                delta: "partial answer before fatal error".to_owned(),
            },
            80,
        );
        st_err.apply_agent_event(
            AgentEvent::Error {
                turn_id: Some(tid2),
                code: medal_protocol::ErrorCode::Provider,
                message: "upstream disconnected".to_owned(),
                recoverable: false,
            },
            80,
        );
        assert!(st_err.transcript.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::Thinking { text, .. } if text.contains("reasoning before crash")
        )));
        assert!(st_err.transcript.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::AssistantMarkdown { markdown } if markdown.contains("partial answer before fatal error")
        )));
        let err_lines: Vec<String> = st_err
            .take_pending_scrollback()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        let ans_pos = err_lines
            .iter()
            .position(|l| l.contains("partial answer before fatal error"))
            .expect("partial answer flushed to scrollback");
        let err_pos = err_lines
            .iter()
            .position(|l| l.contains("upstream disconnected"))
            .expect("error notice emitted");
        assert!(ans_pos < err_pos);

        // 3. UserQuestionRequested flushes pending thinking & markdown before opening modal
        let mut st_q = test_state();
        let _ = st_q.take_pending_scrollback();
        let tid3 = TurnId::new();
        st_q.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid3 }, 80);
        st_q.apply_agent_event(
            AgentEvent::ModelThinkingDelta {
                turn_id: tid3,
                delta: "need clarification".to_owned(),
            },
            80,
        );
        st_q.apply_agent_event(
            AgentEvent::ModelTextDelta {
                turn_id: tid3,
                delta: "Let me ask a quick question.".to_owned(),
            },
            80,
        );
        st_q.apply_agent_event(
            AgentEvent::UserQuestionRequested {
                turn_id: tid3,
                call_id: ToolCallId::new("ask-1").unwrap(),
                request: UserQuestionRequest {
                    question: "Proceed?".to_owned(),
                    options: Vec::new(),
                    multi_select: false,
                    allow_freeform: true,
                },
            },
            80,
        );
        assert!(matches!(st_q.overlay, Some(ActiveOverlay::UserQuestion(_))));
        assert!(st_q.transcript.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::Thinking { text, .. } if text.contains("need clarification")
        )));
        assert!(st_q.transcript.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::AssistantMarkdown { markdown } if markdown.contains("Let me ask a quick question.")
        )));
    }

    #[test]
    fn model_picker_guides_to_login_when_unauthenticated_and_widens_discovered_only_to_ready() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut st = test_state();
        for m in &mut st.models {
            m.auth_ready = false;
            m.auth_tag = Some("no key".to_owned());
        }
        st.apply_tui_event(TuiEvent::OpenModelPicker, 64);
        let h = desired_viewport_height(&st, 64, 20);
        let area = Rect::new(0, 0, 64, h);
        let mut buf = Buffer::empty(area);
        render_inline_viewport(&st, area, 20, &mut buf);
        let text: String = buf
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(text.contains("/login"), "{text}");

        // Enter on empty configured list opens /login
        let act = st.handle_key(key(KeyCode::Enter), 64, 20);
        assert_eq!(act, vec![TuiAction::OpenAuthForProvider(None)]);

        // Discovered gateway picker Tab widens only to authenticated models
        st.models = vec![
            ModelOption {
                provider_id: "anthropic".to_owned(),
                model_id: "claude-sonnet-5-6".to_owned(),
                display_name: "Sonnet".to_owned(),
                protocol: WireProtocol::AnthropicMessages,
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                supports_thinking: true,
                input_per_mtok: None,
                output_per_mtok: None,
                auth_ready: false,
                auth_tag: None,
            },
            ModelOption {
                provider_id: "openai".to_owned(),
                model_id: "gpt-6.3-astra".to_owned(),
                display_name: "Astra".to_owned(),
                protocol: WireProtocol::OpenAiResponses,
                context_window: 1_050_000,
                max_output_tokens: 128_000,
                supports_thinking: true,
                input_per_mtok: None,
                output_per_mtok: None,
                auth_ready: true,
                auth_tag: Some("auth.json".to_owned()),
            },
            ModelOption {
                provider_id: "my-gw".to_owned(),
                model_id: "qwen3-coder".to_owned(),
                display_name: "Qwen3".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                context_window: 128_000,
                max_output_tokens: 16_000,
                supports_thinking: true,
                input_per_mtok: None,
                output_per_mtok: None,
                auth_ready: true,
                auth_tag: Some("auth.json".to_owned()),
            },
        ];
        let mut mp = ModelPickerState::new(st.models.clone());
        mp.discovered = Some(("my-gw".to_owned(), ["qwen3-coder".to_owned()].into()));
        mp.refilter();
        assert_eq!(mp.picker.filtered.len(), 1);
        st.overlay = Some(ActiveOverlay::ModelPicker(mp));
        st.handle_key(key(KeyCode::Tab), 64, 20);
        let Some(ActiveOverlay::ModelPicker(ref widened)) = st.overlay else {
            panic!("expected model picker");
        };
        assert!(widened.discovered.is_none());
        assert!(widened.ready_only);
        assert_eq!(widened.picker.filtered.len(), 2);
        assert!(
            widened
                .picker
                .filtered
                .iter()
                .all(|(i, _)| widened.picker.items[*i].auth_ready)
        );
    }

    #[test]
    fn settings_effort_row_renders_with_per_level_colors() {
        use medal_core::CacheTtl;
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut st = test_state();
        let make_snap = |effort: &str| SettingsSnapshot {
            model_id: "claude-sonnet-5-6".to_owned(),
            effort: effort.to_owned(),
            policy_mode: PolicyMode::Standard,
            cache_ttl: CacheTtl::Standard,
            sandbox_enabled: true,
            sandbox_locked: false,
            read_only: false,
            load_project_memory: true,
            show_live_thinking: false,
            max_tokens: 16_384,
            max_turn_steps: 32,
            base_url: None,
            has_project_config: false,
            trust_project_config: false,
            fullscreen: false,
            mouse_scroll: true,
            markdown_line_numbers: true,
            config_path: "~/.medal/config.toml".to_owned(),
            api_key_summary: "auth.json".to_owned(),
        };

        let render_effort_cell_fg =
            |st: &mut TuiState, effort: &str| -> (String, Option<ratatui::style::Color>) {
                st.apply_tui_event(TuiEvent::OpenSettingsOverlay(make_snap(effort)), 80);
                // Move selection away from Effort row (row index 2) so selection highlight doesn't override color
                st.handle_key(key(KeyCode::Down), 80, 24);
                st.handle_key(key(KeyCode::Down), 80, 24);
                let h = desired_viewport_height(st, 80, 24);
                let area = Rect::new(0, 0, 80, h);
                let mut buf = Buffer::empty(area);
                render_inline_viewport(st, area, 24, &mut buf);
                // Row 0=top border, 1=Section, 2=ModelPicker, 3=Effort
                let row_text: String = (0..80)
                    .map(|x| buf.cell((x, 3)).unwrap().symbol())
                    .collect();
                let byte_idx = row_text.find(effort).expect("effort label missing");
                let label_col = u16::try_from(row_text[..byte_idx].chars().count()).unwrap();
                (row_text, buf.cell((label_col, 3)).unwrap().style().fg)
            };

        let (low_row, low_fg) = render_effort_cell_fg(&mut st, "low");
        let (xhigh_row, xhigh_fg) = render_effort_cell_fg(&mut st, "xhigh");
        assert!(low_row.contains("●○○○○ low"), "{low_row}");
        assert!(xhigh_row.contains("●●●●○ xhigh"), "{xhigh_row}");
        assert_eq!(low_fg, st.theme.effort_low.fg);
        assert_eq!(xhigh_fg, st.theme.effort_xhigh.fg);
        assert_ne!(low_fg, xhigh_fg);
    }
}
