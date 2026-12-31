use super::{
    ContextBreakdown, Deserialize, MAX_INLINE_DIFF_LINES, MAX_INLINE_TOOL_OUTPUT_LINES,
    MAX_INSPECTOR_JSON_BYTES, MetaLine, PolicyMode, Serialize, SessionId, StopReason, ThinkingMode,
    TokenUsage, Value, WireProtocol, display_width, format_bounded_pretty_json_with_limit,
    looks_like_unified_diff,
};

const fn default_peek_command_lines() -> usize {
    10
}

const fn default_peek_output_lines() -> usize {
    24
}

const fn default_peek_output_step() -> usize {
    30
}

const fn default_peek_output_max_lines() -> usize {
    120
}

/// 渐进式工具命令与输出展开行数配置（可序列化并在运行期动态更新）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExpandConfig {
    /// Stage 1 Peek 模式下命令区最大显示行数（默认 10）。
    #[serde(default = "default_peek_command_lines")]
    pub peek_command_lines: usize,
    /// Stage 1 Peek 模式下初始输出显示行数（默认 24）。
    #[serde(default = "default_peek_output_lines")]
    pub peek_output_lines: usize,
    /// 点击 `[+N more]` 每次追加的输出行数步长（默认 30）。
    #[serde(default = "default_peek_output_step")]
    pub peek_output_step: usize,
    /// Stage 1 Peek 模式下输出最大展开行数上限（超过后引导打开 Stage 2 抽屉，默认 120）。
    #[serde(default = "default_peek_output_max_lines")]
    pub peek_output_max_lines: usize,
}

impl Default for ExpandConfig {
    fn default() -> Self {
        Self {
            peek_command_lines: default_peek_command_lines(),
            peek_output_lines: default_peek_output_lines(),
            peek_output_step: default_peek_output_step(),
            peek_output_max_lines: default_peek_output_max_lines(),
        }
    }
}

impl ExpandConfig {
    /// 返回边界安全归一化后的展开配置，防止零值配置导致下溢或停滞。
    pub(crate) fn sanitized(&self) -> Self {
        let peek_command_lines = self.peek_command_lines.max(3);
        let peek_output_lines = self.peek_output_lines.max(1);
        let peek_output_step = self.peek_output_step.max(1);
        let peek_output_max_lines = self.peek_output_max_lines.max(peek_output_lines);
        Self {
            peek_command_lines,
            peek_output_lines,
            peek_output_step,
            peek_output_max_lines,
        }
    }
}

/// 工具卡片的渐进式展开层级（Stage 0 折叠 / Stage 1 原地受控 Peek）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExpandLevel {
    /// Stage 0：紧凑折叠态。
    Collapsed,
    /// Stage 1：原地受控预览态（输出最多展示 `output_limit` 行）。
    Peek {
        /// 当前允许展示的最大输出行数。
        output_limit: usize,
    },
}

/// 点击条目内联操作胶囊（Pill）触发的语义动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryClickAction {
    /// 在 `Collapsed` 与 `Peek` 间切换。
    ToggleCollapse,
    /// 在 `Peek` 态下按步长追加展示更多输出行。
    PeekMoreOutput,
    /// 打开 Stage 2 独立可滚动 `ToolInspector` 抽屉。
    OpenDrawer,
    /// 复制原始未截断命令或结构化入参到剪贴板。
    CopyCommand,
    /// 复制完整输出（含已加载溢写文件）到剪贴板。
    CopyOutput,
}

/// 渲染行内可点击操作胶囊的列坐标命中区（相对条目首行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineHitZone {
    /// 相对该条目首渲染行的行偏移（`0` 表示标题行）。
    pub line_offset: usize,
    /// 起始显示列（含）。
    pub col_start: u16,
    /// 结束显示列（不含）。
    pub col_end: u16,
    /// 命中后触发的点击动作。
    pub action: EntryClickAction,
}

/// 单条 Transcript 渲染产物（带行元数据与可点击内联胶囊命中区）。
pub(crate) struct RenderedEntry {
    pub lines: Vec<MetaLine>,
    pub hit_zones: Vec<InlineHitZone>,
}

/// 启动横幅元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BannerInfo {
    /// 软件版本。
    pub version: String,
    /// 当前模型 ID。
    pub model_id: String,
    /// 当前提供商标识。
    pub provider_id: String,
    /// 当前凭据来源脱敏状态（如 `auth.json (sk-ant…9f2a)` 或 `missing`）。
    pub api_key_status: String,
    /// 当前模型的 Provider 是否已完成凭据/端点就绪校验。
    pub provider_ready: bool,
    /// 线协议类型。
    pub protocol: WireProtocol,
    /// 当前思考配置描述。
    pub thinking: ThinkingMode,
    /// 当前推理深度标签。
    pub effort: Option<String>,
    /// 当前策略模式。
    pub policy_mode: PolicyMode,
    /// 是否启用 OS 沙箱。
    pub sandbox_enabled: bool,
    /// 工作区路径。
    pub workspace: String,
    /// 当前 Git 分支（如有）。
    pub git_branch: Option<String>,
    /// 当前会话 ID。
    pub session_id: SessionId,
    /// 已加载记忆文件数。
    pub memory_count: usize,
    /// 内建斜杠命令数。
    pub builtin_command_count: usize,
    /// 已发现自定义命令数。
    pub custom_command_count: usize,
    /// 已发现 Agent Skill 数量。
    pub skill_count: usize,
}

/// 附着的工作区文件/目录胶囊摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentSummary {
    /// 相对工作区的路径。
    pub display_path: String,
    /// 是否为目录清单。
    pub is_dir: bool,
    /// 附着字节数。
    pub bytes: usize,
}

/// 结构化会话日志条目，用于按块刷入 Scrollback 与全屏点击展开查看。
#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptEntry {
    /// 启动欢迎卡片。
    Banner(BannerInfo),
    /// 用户输入消息。
    UserMessage {
        /// 原始用户输入文本。
        text: String,
        /// `@path` 展开附件列表。
        attachments: Vec<AttachmentSummary>,
    },
    /// 模型思考块。
    Thinking {
        /// 完整思考过程正文。
        text: String,
        /// 思考持续耗时（毫秒）。
        duration_ms: u64,
        /// 行数统计。
        line_count: usize,
    },
    /// 助手 Markdown 回复块。
    AssistantMarkdown {
        /// 原始 Markdown 文本。
        markdown: String,
    },
    /// 工具调用与执行结果卡片。
    ToolExecution {
        /// 调用 ID。
        call_id: String,
        /// 工具名称。
        tool_name: String,
        /// 格式化后的一句话标题（如 `Edit(src/lib.rs)`）。
        header_summary: String,
        /// 可选精简 JSON 入参。
        input: Option<Value>,
        /// 单行输出预览。
        output_preview: String,
        /// 可选多行完整输出。
        full_output: Option<String>,
        /// 若超长输出被溢写到磁盘，记录其文件路径供按需懒加载。
        spill_path: Option<String>,
        /// 若输出经过截断，记录原始字节数以便 UI 提示。
        original_output_bytes: Option<usize>,
        /// 用户在详情抽屉按需懒加载后的完整溢写文件内容。
        loaded_spill_output: Option<String>,
        /// 是否出错。
        is_error: bool,
        /// 耗时毫秒。
        duration_ms: u64,
    },
    /// 本地 `!shell` 快捷执行记录。
    LocalShell {
        /// 执行的命令。
        command: String,
        /// 退出码。
        exit_code: Option<i32>,
        /// 附加说明或错误信息。
        notice: Option<String>,
    },
    /// 斜杠命令多行文本或 Diff 报表。
    CommandReport {
        /// 报表标题。
        title: String,
        /// 报表正文。
        body: String,
        /// 是否为 Unified Diff 内容。
        is_diff: bool,
    },
    /// `/context` 可视化上下文预算报告。
    ContextReport(ContextBreakdown),
    /// 系统通知、模式变更或错误横幅。
    Notice {
        /// 通知文本。
        text: String,
        /// 是否为错误提示。
        is_error: bool,
    },
    /// 无密钥或启动配置异常时的开箱引导卡片。
    SetupCard {
        /// 引导标题。
        title: String,
        /// `(标签, 说明)` 行列表。
        items: Vec<(String, String)>,
        /// 底部下一步操作提示。
        hint: String,
    },
    /// 单轮 Turn 结束统计分隔线。
    TurnSummary {
        /// 停止原因。
        stop_reason: StopReason,
        /// 本轮 Token 统计。
        usage: TokenUsage,
        /// 墙钟耗时毫秒。
        duration_ms: u64,
        /// 预估美元费用。
        estimated_cost_usd: Option<f64>,
    },
}

impl TranscriptEntry {
    /// 判断该条目是否具备“折叠/展开”切换意义（用于全屏点击展开与 `Ctrl+O` 抽屉）。
    pub fn is_expandable(&self) -> bool {
        matches!(
            self,
            Self::Thinking { .. } | Self::ToolExecution { .. } | Self::CommandReport { .. }
        )
    }

    /// 返回未截断的原始命令（针对 `shell_exec`/`shell_bg_start`）或格式化后的工具入参文本。
    pub fn raw_command_text(&self) -> Option<String> {
        match self {
            Self::ToolExecution {
                tool_name, input, ..
            } => {
                let val = input.as_ref()?;
                match tool_name.as_str() {
                    "shell_exec" | "shell_bg_start" => val
                        .get("command")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    "spawn_subagent" => val
                        .get("prompt")
                        .or_else(|| val.get("task"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    _ => {
                        if val.as_object().is_some_and(serde_json::Map::is_empty) {
                            None
                        } else {
                            let (pretty, _) = format_bounded_pretty_json_with_limit(
                                val,
                                MAX_INSPECTOR_JSON_BYTES,
                            );
                            (!pretty.is_empty()).then_some(pretty)
                        }
                    }
                }
            }
            Self::LocalShell { command, .. } if !command.is_empty() => Some(command.clone()),
            _ => None,
        }
    }

    /// 返回原始命令/入参的 `(行数, 字符数)` 统计。
    pub fn command_summary_stats(&self) -> Option<(usize, usize)> {
        let raw = self.raw_command_text()?;
        if raw.is_empty() {
            return None;
        }
        let lines = raw.lines().count().max(1);
        let chars = raw.chars().count();
        Some((lines, chars))
    }

    /// 判断工具标题中的命令/入参是否被截断省略或跨越多行。
    pub fn is_command_truncated(&self) -> bool {
        let Self::ToolExecution {
            tool_name,
            header_summary,
            input,
            ..
        } = self
        else {
            return false;
        };
        if header_summary.contains('…') {
            return true;
        }
        let Some(val) = input.as_ref() else {
            return false;
        };
        match tool_name.as_str() {
            "shell_exec" | "shell_bg_start" => val
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|c| c.contains('\n') || display_width(c) > 56),
            "spawn_subagent" => val
                .get("prompt")
                .or_else(|| val.get("task"))
                .and_then(Value::as_str)
                .is_some_and(|p| p.contains('\n') || display_width(p) > 44),
            "ask_user" => val
                .get("question")
                .and_then(Value::as_str)
                .is_some_and(|q| q.contains('\n') || display_width(q) > 48),
            "grep" => val
                .get("pattern")
                .and_then(Value::as_str)
                .is_some_and(|p| p.contains('\n') || display_width(p) > 32),
            _ => false,
        }
    }

    /// 返回工具当前可展示的有效完整输出（优先使用已懒加载的溢写文件内容）。
    pub fn effective_output(&self) -> Option<&str> {
        match self {
            Self::ToolExecution {
                loaded_spill_output,
                full_output,
                ..
            } => loaded_spill_output.as_deref().or(full_output.as_deref()),
            Self::CommandReport { body, .. } => Some(body.as_str()),
            Self::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        }
    }

    /// 返回用于复制到剪贴板的输出正文（若无完整输出则回退到单行预览）。
    pub fn output_copy_text(&self) -> Option<String> {
        match self {
            Self::ToolExecution {
                loaded_spill_output,
                full_output,
                output_preview,
                ..
            } => loaded_spill_output
                .as_deref()
                .or(full_output.as_deref())
                .or((!output_preview.trim().is_empty()).then_some(output_preview.as_str()))
                .map(str::to_owned),
            Self::CommandReport { body, .. } if !body.is_empty() => Some(body.clone()),
            Self::Thinking { text, .. } if !text.is_empty() => Some(text.clone()),
            _ => None,
        }
    }

    /// 判断条目的输出在 Stage 0 折叠视图下是否发生截断或存在磁盘溢写。
    pub fn is_output_truncated(&self) -> bool {
        match self {
            Self::ToolExecution {
                tool_name,
                full_output,
                loaded_spill_output,
                spill_path,
                original_output_bytes,
                ..
            } => {
                if spill_path.is_some() || original_output_bytes.is_some() {
                    return true;
                }
                let Some(full) = loaded_spill_output.as_deref().or(full_output.as_deref()) else {
                    return false;
                };
                if matches!(tool_name.as_str(), "edit_file" | "multi_edit")
                    || looks_like_unified_diff(full)
                {
                    full.lines().count() > MAX_INLINE_DIFF_LINES
                } else {
                    full.lines().count() > MAX_INLINE_TOOL_OUTPUT_LINES
                }
            }
            Self::CommandReport { body, is_diff, .. } => {
                let limit = if *is_diff { 120 } else { 80 };
                body.lines().count() > limit
            }
            Self::Thinking { .. } => true,
            _ => false,
        }
    }

    /// 返回条目进入 Stage 1 原地 Peek 时的初始输出行数上限。
    pub(crate) fn initial_peek_output_limit(&self, cfg: &ExpandConfig) -> usize {
        match self {
            Self::CommandReport { is_diff, .. } => {
                let base: usize = if *is_diff { 120 } else { 80 };
                base.saturating_add(cfg.peek_output_step)
            }
            _ => cfg.peek_output_lines,
        }
    }

    /// 返回条目在 Stage 1 原地 Peek 中允许展开的最大输出行数上限。
    pub(crate) fn max_peek_output_limit(&self, cfg: &ExpandConfig) -> usize {
        match self {
            Self::CommandReport { is_diff, .. } => {
                let base: usize = if *is_diff { 120 } else { 80 };
                base.saturating_add(cfg.peek_output_max_lines.max(cfg.peek_output_step))
            }
            _ => cfg.peek_output_max_lines,
        }
    }
}

/// 整场会话的不可变/追加 Transcript 记录。
#[derive(Debug, Default, Clone)]
pub struct TranscriptLog {
    entries: Vec<TranscriptEntry>,
    revision: u64,
}

impl TranscriptLog {
    /// 创建空日志。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加条目并返回其索引。
    pub fn push(&mut self, entry: TranscriptEntry) -> usize {
        let idx = self.entries.len();
        self.entries.push(entry);
        idx
    }

    /// 为指定索引的 `ToolExecution` 条目注入按需懒加载的完整溢写输出文本。
    pub fn set_loaded_spill_output(&mut self, entry_idx: usize, content: String) -> bool {
        let Some(TranscriptEntry::ToolExecution {
            loaded_spill_output,
            ..
        }) = self.entries.get_mut(entry_idx)
        else {
            return false;
        };
        *loaded_spill_output = Some(content);
        true
    }

    /// 返回日志中所有可展开条目（`ToolExecution` / `CommandReport` / `Thinking`）的索引列表。
    pub fn expandable_indices(&self) -> Vec<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| e.is_expandable().then_some(idx))
            .collect()
    }

    /// 清空全部条目。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    /// 截断尾部未提交条目（如失败推理步回滚幽灵思考条目）；若长度实际缩减则递增版本号并返回 `true`。
    pub fn truncate(&mut self, len: usize) -> bool {
        if self.entries.len() > len {
            self.entries.truncate(len);
            self.revision = self.revision.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// 保留可选首条欢迎横幅并整体替换为新的重放条目（用于 `/rewind` / `/fork` 分叉后同步详情查看器）。
    pub fn replace_after_banner(&mut self, entries: Vec<TranscriptEntry>) {
        let banner = self
            .entries
            .first()
            .filter(|e| matches!(e, TranscriptEntry::Banner(_)))
            .cloned();
        self.entries.clear();
        if let Some(b) = banner {
            self.entries.push(b);
        }
        self.entries.extend(entries);
        self.revision = self.revision.wrapping_add(1);
    }

    /// 返回当前全部条目切片。
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    /// 返回结构性重置版本号（仅在 `clear` / `replace_after_banner` 时递增）。
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}
