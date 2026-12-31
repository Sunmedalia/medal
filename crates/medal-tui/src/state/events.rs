//! TUI 外部事件输入（[`TuiEvent`]）、命令输出（[`TuiAction`]）与状态同步归约。

use std::fmt;

use medal_core::{ContextBreakdown, RewindPoint};
use medal_protocol::{
    ApprovalDecision, EntryId, PolicyMode, SessionId, TodoItem, ToolCallId, UserQuestionResponse,
};
use medal_protocol::{ModelPricing, WireProtocol};

use crate::overlay_auth::{AuthOverlayState, AuthProbeStatus, ProviderAuthItem};
use crate::overlay_doctor::{DoctorCheckItem, DoctorOverlayState};
use crate::overlay_settings::{SettingsOverlayState, SettingsSnapshot};
use crate::overlay_statusbar::StatusBarOverlayState;
use crate::popup::{ActiveOverlay, ModelOption, QuickSelectOverlayState, SessionOption};
use crate::status_bar::StatusBarConfig;
use crate::theme::ThemeConfig;
use crate::transcript::{
    AttachmentSummary, BannerInfo, ExpandConfig, TranscriptEntry, render_entry_compact_with_opts,
};

use super::turn::TurnRuntimeState;
use super::{MAX_HYDRATE_SCROLLBACK_ENTRIES, ScreenMode, TuiSessionInfo, TuiState};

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
    OpenApproverModels {
        title: String,
        items: Vec<crate::popup::QuickSelectItem>,
    },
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
    /// 更新渐进式工具命令/输出展开行数配置。
    ExpandConfigUpdated(ExpandConfig),
    /// 磁盘溢写输出文件按需懒加载完成回执。
    SpillFileLoaded {
        /// 对应的 `TranscriptLog` 条目索引。
        entry_idx: usize,
        /// 发起加载时的溢写文件路径（用于防跨条目污染校验）。
        spill_path: String,
        /// 发起加载时的 `TuiState::transcript_generation`（用于防跨会话/跨重放污染校验）。
        transcript_generation: u64,
        /// 读取结果（成功为完整 UTF-8 文本，失败为人类可读错误信息）。
        result: Result<String, String>,
    },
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
    /// 从回退选择器执行无损分叉，并可选将原用户输入回填到输入框以便编辑重发。
    ForkToEntry {
        /// 回退目标父节点 ID。
        entry_id: EntryId,
        /// 需要回填到输入框的原用户输入文本。
        restored_input: Option<String>,
    },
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
    /// 按需异步加载磁盘上的超长工具溢写输出文件。
    LoadSpillFile {
        /// 目标 `TranscriptLog` 条目索引。
        entry_idx: usize,
        /// 溢写文件路径。
        spill_path: String,
        /// 发起加载时的 `TuiState::transcript_generation`。
        transcript_generation: u64,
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
            Self::ForkToEntry {
                entry_id,
                restored_input,
            } => f
                .debug_struct("ForkToEntry")
                .field("entry_id", entry_id)
                .field("has_restored_input", &restored_input.is_some())
                .finish(),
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
            Self::LoadSpillFile {
                entry_idx,
                spill_path,
                transcript_generation,
            } => f
                .debug_struct("LoadSpillFile")
                .field("entry_idx", entry_idx)
                .field("spill_path", spill_path)
                .field("transcript_generation", transcript_generation)
                .finish(),
            Self::Quit => f.write_str("Quit"),
        }
    }
}

impl TuiState {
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
                self.transcript_generation = self.transcript_generation.wrapping_add(1);
                if matches!(self.overlay, Some(ActiveOverlay::ToolInspector(_))) {
                    self.overlay = None;
                }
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

    #[allow(clippy::too_many_lines)]
    fn apply_overlay_or_meta_event(&mut self, event: TuiEvent, width: u16) {
        match event {
            TuiEvent::OpenApproverModels { title, items } => {
                let mut picker = crate::popup::PickerState::new(title, items, false);
                picker.selected = picker
                    .items
                    .iter()
                    .position(|item| item.is_active)
                    .unwrap_or(0);
                picker.sync_scroll();
                self.open_overlay(ActiveOverlay::ApproverPicker(picker));
            }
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
                    self.fullscreen.close_prompt_rail();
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
            TuiEvent::ExpandConfigUpdated(cfg) => {
                self.set_expand_config(cfg);
            }
            TuiEvent::SpillFileLoaded {
                entry_idx,
                spill_path,
                transcript_generation,
                result,
            } => {
                self.on_spill_file_loaded(
                    entry_idx,
                    &spill_path,
                    transcript_generation,
                    result,
                    width,
                );
            }
            _ => {}
        }
    }

    fn on_spill_file_loaded(
        &mut self,
        entry_idx: usize,
        spill_path: &str,
        transcript_generation: u64,
        result: Result<String, String>,
        width: u16,
    ) {
        // 防跨会话/跨重放/跨条目污染：必须同时匹配世代号与目标条目的当前 spill_path
        if transcript_generation != self.transcript_generation {
            return;
        }
        let matches_target = matches!(
            self.transcript.entries().get(entry_idx),
            Some(TranscriptEntry::ToolExecution {
                spill_path: Some(current_path),
                ..
            }) if current_path == spill_path
        );
        if !matches_target {
            return;
        }
        match result {
            Ok(text) => {
                if self.transcript.set_loaded_spill_output(entry_idx, text) {
                    self.fullscreen.invalidate_rendered_lines();
                }
                if let Some(ActiveOverlay::ToolInspector(insp)) = &mut self.overlay
                    && insp.entry_idx == entry_idx
                {
                    insp.on_spill_loaded(entry_idx, Ok(()), &self.transcript);
                }
            }
            Err(err) => {
                if let Some(ActiveOverlay::ToolInspector(insp)) = &mut self.overlay
                    && insp.entry_idx == entry_idx
                {
                    insp.on_spill_loaded(entry_idx, Err(&err), &self.transcript);
                } else {
                    self.push_notice(format!("failed to load spill file: {err}"), true, width);
                }
            }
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
        self.config.sandbox_enabled = banner.sandbox_enabled;
        self.transcript.clear();
        self.transcript_generation = self.transcript_generation.wrapping_add(1);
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
}

// Block writes before dispatch: runtime reconfiguration rejects active turns and compaction.
pub(super) fn requires_idle_runtime(action: &TuiAction) -> bool {
    match action {
        TuiAction::SaveProviderAuth { .. }
        | TuiAction::RemoveProviderAuth { .. }
        | TuiAction::ReloadConfigFromDisk
        | TuiAction::RunDoctorRepairAll
        | TuiAction::RefreshDoctor
        | TuiAction::SwitchModel(_)
        | TuiAction::SwitchSession(_)
        | TuiAction::ForkToEntry { .. } => true,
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
