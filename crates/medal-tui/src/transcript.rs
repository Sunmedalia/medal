//! 结构化会话 Transcript 模型、智能工具摘要头、Scrollback/详情双模式渲染与 DAG 历史重放。

use std::collections::HashMap;
use std::fmt::Write as _;

use medal_core::{ContextBreakdown, ThinkingMode};
use medal_protocol::{
    ContentBlock, EntryPayload, PolicyMode, ReasoningEffort, SessionEntry, SessionId, StopReason,
    TokenUsage,
};
use medal_provider::{ModelPricing, WireProtocol};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diff::{looks_like_unified_diff, render_unified_diff_capped};
use crate::markdown::{MarkdownRenderOptions, render_markdown_with_meta};
use crate::popup::escape_untrusted_text;
use crate::theme::ThemePalette;
use crate::wrap::{
    VisualLineMeta, display_width, truncate_str_to_width, wrap_line, wrap_line_with_meta,
};

type MetaLine = (ratatui::text::Line<'static>, VisualLineMeta);

fn push_hard_line(out: &mut Vec<MetaLine>, line: ratatui::text::Line<'static>) {
    out.push((line, VisualLineMeta::default()));
}

fn extend_hard_lines(out: &mut Vec<MetaLine>, lines: Vec<ratatui::text::Line<'static>>) {
    out.extend(lines.into_iter().map(|l| (l, VisualLineMeta::default())));
}

const MAX_INLINE_DIFF_LINES: usize = 24;
const MAX_INLINE_TOOL_OUTPUT_LINES: usize = 6;
const MAX_EXPANDED_INPUT_LINE_BYTES: usize = 2048;
const MAX_PRETTY_JSON_BYTES: usize = 24 * 1024;
pub(crate) const MAX_INSPECTOR_JSON_BYTES: usize = 256 * 1024;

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

fn flush_shell_segment(
    out: &mut Vec<String>,
    cur: &mut String,
    indent: &mut bool,
    next_indent: bool,
) {
    let trimmed_end = cur.trim_end_matches([' ', '\t']);
    if !trimmed_end.is_empty() {
        if *indent {
            out.push(format!("  {}", trimmed_end.trim_start_matches([' ', '\t'])));
        } else {
            out.push(trimmed_end.to_owned());
        }
    }
    cur.clear();
    *indent = next_indent;
}

/// 智能拆分超长 Shell 管道与链式命令（识别单/双引号与反斜杠转义，在引号外按 `&&`/`||`/`|`/; 折行展示）。
///
/// 仅用于 Stage 1 Peek 与 Stage 2 Drawer 的可读多行展示；复制命令时始终保留原始未修改命令文本。
pub fn format_shell_command_lines(cmd: &str) -> Vec<String> {
    if cmd.trim().is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut in_single, mut in_double, mut escaped, mut pending_indent) =
        (false, false, false, false);
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        if ch == '\r' {
            continue;
        }
        if ch == '\n' {
            escaped = false;
            flush_shell_segment(&mut out, &mut cur, &mut pending_indent, false);
            continue;
        }
        if in_single {
            cur.push(ch);
            in_single = ch != '\'';
            continue;
        }
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if in_double {
            cur.push(ch);
            in_double = ch != '"';
            continue;
        }
        if ch == '\'' {
            in_single = true;
            cur.push(ch);
            continue;
        }
        if ch == '"' {
            in_double = true;
            cur.push(ch);
            continue;
        }

        let next = chars.get(i).copied();
        let split_op: Option<(&str, usize)> = match (ch, next) {
            ('&', Some('&')) => Some(("&&", 1)),
            ('|', Some('|')) => Some(("||", 1)),
            ('|', Some('&')) => Some(("|&", 1)),
            (';', Some(';')) => Some((";;", 1)),
            ('|', _) => Some(("|", 0)),
            (';', _) => Some((";", 0)),
            _ => None,
        };
        if let Some((op, extra_step)) = split_op {
            let trimmed_len = cur.trim_end_matches([' ', '\t']).len();
            cur.truncate(trimmed_len);
            if !cur.is_empty() && op != ";" && op != ";;" {
                cur.push(' ');
            }
            cur.push_str(op);
            i += extra_step;
            while i < chars.len() && matches!(chars[i], ' ' | '\t') {
                i += 1;
            }
            if i < chars.len() && chars[i] == '\r' {
                i += 1;
            }
            if i < chars.len() && chars[i] == '\n' {
                i += 1;
            }
            flush_shell_segment(&mut out, &mut cur, &mut pending_indent, true);
            continue;
        }

        cur.push(ch);
    }

    flush_shell_segment(&mut out, &mut cur, &mut pending_indent, false);
    out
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

/// 根据工具名与结构化 JSON 入参生成人类可读的紧凑卡片标题。
pub fn format_tool_header(tool_name: &str, input: Option<&Value>) -> String {
    let Some(val) = input else {
        return tool_name.to_owned();
    };
    let str_field = |key: &str| -> Option<&str> {
        val.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let num_field = |key: &str| -> Option<u64> { val.get(key).and_then(Value::as_u64) };

    match tool_name {
        "read_file" => {
            let path = str_field("path").unwrap_or("?");
            match (num_field("start_line"), num_field("end_line")) {
                (Some(s), Some(e)) => format!("Read({path} L{s}-{e})"),
                (Some(s), None) => format!("Read({path} L{s}+)"),
                _ => format!("Read({path})"),
            }
        }
        "list_dir" => {
            let path = str_field("path").unwrap_or(".");
            format!("List({path})")
        }
        "edit_file" => format!("Edit({})", str_field("path").unwrap_or("?")),
        "multi_edit" => {
            let path = str_field("path").unwrap_or("?");
            let count = val
                .get("edits")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if count > 0 {
                format!("MultiEdit({path} · {count} edits)")
            } else {
                format!("MultiEdit({path})")
            }
        }
        "write_file" => format!("Write({})", str_field("path").unwrap_or("?")),
        "glob" => {
            let pat = str_field("pattern").unwrap_or("*");
            match str_field("base_dir").or_else(|| str_field("path")) {
                Some(p) if p != "." => format!("Glob({pat} in {p})"),
                _ => format!("Glob({pat})"),
            }
        }
        "grep" => {
            let pat = truncate_str_to_width(str_field("pattern").unwrap_or("?"), 32);
            match str_field("path") {
                Some(p) if p != "." => format!("Grep(\"{pat}\" in {p})"),
                _ => format!("Grep(\"{pat}\")"),
            }
        }
        "shell_exec" => {
            let cmd = str_field("command").unwrap_or("?");
            let single = medal_protocol::collapse_whitespace_preview(cmd, 128);
            format!("Bash({})", truncate_str_to_width(&single, 56))
        }
        "shell_bg_start" => {
            let cmd = str_field("command").unwrap_or("?");
            let single = medal_protocol::collapse_whitespace_preview(cmd, 128);
            format!("BgStart({})", truncate_str_to_width(&single, 52))
        }
        "shell_bg_poll" => match str_field("job_id") {
            Some(id) => format!("BgPoll({id})"),
            None => "BgPoll(list)".to_owned(),
        },
        "shell_bg_stop" => format!("BgStop({})", str_field("job_id").unwrap_or("?")),
        "todo_write" => format_todo_header(val),
        "ask_user" => {
            let q = str_field("question").unwrap_or("?");
            let single = medal_protocol::collapse_whitespace_preview(q, 128);
            format!("Ask(\"{}\")", truncate_str_to_width(&single, 48))
        }
        "spawn_subagent" => format_subagent_header(val),
        _ => {
            let compact = truncate_str_to_width(&val.to_string(), 48);
            format!("{tool_name}({compact})")
        }
    }
}

fn format_todo_header(val: &Value) -> String {
    if let Some(arr) = val.get("items").and_then(Value::as_array) {
        let done = arr
            .iter()
            .filter(|it| it.get("status").and_then(Value::as_str) == Some("completed"))
            .count();
        format!("Todo({done}/{} done)", arr.len())
    } else {
        "Todo(update)".to_owned()
    }
}

fn format_subagent_header(val: &Value) -> String {
    let str_field = |key: &str| {
        val.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let task = str_field("task")
        .or_else(|| str_field("prompt"))
        .unwrap_or("subtask");
    let single = medal_protocol::collapse_whitespace_preview(task, 128);
    let mut tags = Vec::new();
    if let Some(m) = str_field("model") {
        tags.push(m.to_owned());
    }
    if let Some(e) = str_field("effort") {
        tags.push(format!("effort={e}"));
    }
    if val.get("read_only").and_then(Value::as_bool) == Some(false) {
        tags.push("rw".to_owned());
    }
    let summary = truncate_str_to_width(&single, 44);
    if tags.is_empty() {
        format!("Subagent({summary})")
    } else {
        format!("Subagent[{}]({summary})", tags.join(","))
    }
}

/// 两行终端勋章，使用单列字符，避免 emoji 在不同终端的宽度差异。
pub fn render_banner(
    info: &BannerInfo,
    width: u16,
    theme: &ThemePalette,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::text::{Line, Span};
    let workspace = std::path::Path::new(&info.workspace)
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or(&info.workspace);
    let branch = info
        .git_branch
        .as_deref()
        .map_or_else(String::new, |b| format!("  ·  {b}"));
    let rows = [
        Line::from(vec![
            Span::styled("  ╲ ╱  ", theme.accent),
            Span::styled("medal", theme.bold),
            Span::styled(format!("  v{}", info.version), theme.dim),
        ]),
        Line::from(vec![
            Span::styled("   ◉   ", theme.warn),
            Span::styled(format!("{workspace}{branch}"), theme.dim),
        ]),
    ];
    rows.iter()
        .map(|line| crate::wrap::truncate_line_to_width(line, width))
        .collect()
}

/// 以紧凑模式将单条 [`TranscriptEntry`] 渲染为可刷入原生 Scrollback 的行序列。
pub fn render_entry_compact(
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    show_thinking: bool,
) -> Vec<ratatui::text::Line<'static>> {
    render_entry_compact_with_opts(
        entry,
        width,
        theme,
        show_thinking,
        MarkdownRenderOptions::default(),
    )
}

/// 按自定义 [`MarkdownRenderOptions`] 渲染紧凑条目。
pub fn render_entry_compact_with_opts(
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    show_thinking: bool,
    md_opts: MarkdownRenderOptions,
) -> Vec<ratatui::text::Line<'static>> {
    render_entry_compact_with_meta(entry, width, theme, show_thinking, md_opts)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

/// 按自定义 [`MarkdownRenderOptions`] 渲染紧凑条目并附带软折与装饰槽元数据。
pub(crate) fn render_entry_compact_with_meta(
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    show_thinking: bool,
    md_opts: MarkdownRenderOptions,
) -> Vec<MetaLine> {
    let default_cfg = ExpandConfig::default();
    render_entry_progressive(
        entry,
        width,
        theme,
        show_thinking,
        ToolExpandLevel::Collapsed,
        false,
        &default_cfg,
        md_opts,
    )
    .lines
}

/// 在全屏展开视图中渲染单条 [`TranscriptEntry`]（支持逐项展开）。
pub fn render_entry_inspector(
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    expanded: bool,
) -> Vec<ratatui::text::Line<'static>> {
    render_entry_inspector_with_opts(
        entry,
        width,
        theme,
        expanded,
        MarkdownRenderOptions::default(),
    )
}

/// 按自定义 [`MarkdownRenderOptions`] 在详情/全屏视图中渲染条目。
pub fn render_entry_inspector_with_opts(
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    expanded: bool,
    md_opts: MarkdownRenderOptions,
) -> Vec<ratatui::text::Line<'static>> {
    render_entry_inspector_with_meta(entry, width, theme, expanded, md_opts)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

/// 在详情/全屏视图中渲染条目并附带软折与装饰槽元数据。
pub(crate) fn render_entry_inspector_with_meta(
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    expanded: bool,
    md_opts: MarkdownRenderOptions,
) -> Vec<MetaLine> {
    let default_cfg = ExpandConfig::default();
    let level = if expanded {
        ToolExpandLevel::Peek {
            output_limit: default_cfg.peek_output_lines,
        }
    } else {
        ToolExpandLevel::Collapsed
    };
    render_entry_progressive(
        entry,
        width,
        theme,
        expanded,
        level,
        true,
        &default_cfg,
        md_opts,
    )
    .lines
}

/// 以 3 阶段渐进式披露模型渲染单条 [`TranscriptEntry`]，产出视觉行元数据与内联胶囊命中区。
#[expect(
    clippy::too_many_arguments,
    reason = "progressive entry renderer needs mode, level, and config"
)]
pub(crate) fn render_entry_progressive(
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    show_thinking: bool,
    expand_level: ToolExpandLevel,
    in_fullscreen: bool,
    expand_cfg: &ExpandConfig,
    md_opts: MarkdownRenderOptions,
) -> RenderedEntry {
    use ratatui::text::Line;

    let w = width.max(12);
    let cfg = expand_cfg.sanitized();
    let mut out: Vec<MetaLine> = Vec::new();
    let mut hit_zones: Vec<InlineHitZone> = Vec::new();
    match entry {
        TranscriptEntry::Banner(info) => {
            extend_hard_lines(&mut out, render_banner(info, w, theme));
            return RenderedEntry {
                lines: out,
                hit_zones,
            };
        }
        TranscriptEntry::UserMessage { text, attachments } => {
            render_user_message(&mut out, text, attachments, w, theme);
        }
        TranscriptEntry::Thinking {
            text,
            duration_ms,
            line_count,
        } => {
            render_thinking_block(
                &mut out,
                text,
                *duration_ms,
                *line_count,
                w,
                theme,
                show_thinking,
            );
        }
        TranscriptEntry::AssistantMarkdown { markdown } => {
            out.extend(render_markdown_with_meta(markdown, w, theme, md_opts));
        }
        TranscriptEntry::ToolExecution { .. } => {
            render_tool_execution_progressive(
                &mut out,
                &mut hit_zones,
                entry,
                w,
                theme,
                expand_level,
                in_fullscreen,
                &cfg,
            );
        }
        TranscriptEntry::LocalShell {
            command,
            exit_code,
            notice,
        } => render_local_shell(&mut out, command, *exit_code, notice.as_deref(), theme),
        TranscriptEntry::CommandReport {
            title,
            body,
            is_diff,
        } => render_command_report(
            &mut out,
            &mut hit_zones,
            title,
            body,
            *is_diff,
            w,
            theme,
            expand_level,
            in_fullscreen,
            &cfg,
        ),
        TranscriptEntry::ContextReport(bd) => render_context_report(&mut out, bd, w, theme),
        TranscriptEntry::Notice { text, is_error } => {
            render_notice(&mut out, text, *is_error, w, theme);
        }
        TranscriptEntry::SetupCard { title, items, hint } => {
            render_setup_card(&mut out, title, items, hint, w, theme);
        }
        TranscriptEntry::TurnSummary {
            stop_reason,
            usage,
            duration_ms,
            estimated_cost_usd,
        } => render_turn_summary(
            &mut out,
            *stop_reason,
            *usage,
            *duration_ms,
            *estimated_cost_usd,
            theme,
        ),
    }
    push_hard_line(&mut out, Line::default());
    RenderedEntry {
        lines: out,
        hit_zones,
    }
}

fn render_user_message(
    out: &mut Vec<MetaLine>,
    text: &str,
    attachments: &[AttachmentSummary],
    width: u16,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};
    let cont = Span::styled("▎  ", theme.user_bar);
    for (idx, raw_line) in text.lines().enumerate() {
        let prefix = if idx == 0 {
            Span::styled("▎❯ ", theme.user_bar)
        } else {
            cont.clone()
        };
        out.extend(wrap_line_with_meta(
            &Line::from(Span::styled(raw_line.to_owned(), theme.user_text)),
            width,
            Some(prefix),
            Some(&cont),
            false,
        ));
    }
    if text.trim().is_empty() {
        push_hard_line(out, Line::from(Span::styled("▎❯", theme.user_bar)));
    }
    for att in attachments {
        let label = if att.is_dir {
            format!("  📎 {}/", att.display_path)
        } else {
            format!("  📎 {} ({} B)", att.display_path, att.bytes)
        };
        push_hard_line(out, Line::from(Span::styled(label, theme.dim)));
    }
}

fn render_thinking_block(
    out: &mut Vec<MetaLine>,
    text: &str,
    duration_ms: u64,
    line_count: usize,
    width: u16,
    theme: &ThemePalette,
    show_thinking: bool,
) {
    use ratatui::text::{Line, Span};
    let dur = format_duration_tenths(duration_ms);
    if show_thinking {
        push_hard_line(
            out,
            Line::from(Span::styled(
                format!("▾ Thought for {dur} ({line_count} lines)"),
                theme.thinking,
            )),
        );
        let bar = Span::styled("  │ ", theme.dim);
        for line in text.lines() {
            out.extend(wrap_line_with_meta(
                &Line::from(Span::styled(line.to_owned(), theme.thinking)),
                width,
                Some(bar.clone()),
                Some(&bar),
                true,
            ));
        }
    } else {
        push_hard_line(
            out,
            Line::from(Span::styled(
                format!("▸ Thought for {dur} ({line_count} lines)"),
                theme.thinking,
            )),
        );
    }
}

fn push_span_col(
    spans: &mut Vec<ratatui::text::Span<'static>>,
    cur_col: &mut usize,
    text: String,
    style: ratatui::style::Style,
) {
    *cur_col = cur_col.saturating_add(display_width(&text));
    spans.push(ratatui::text::Span::styled(text, style));
}

fn push_pill_span(
    spans: &mut Vec<ratatui::text::Span<'static>>,
    cur_col: &mut usize,
    label: String,
    style: ratatui::style::Style,
    action: EntryClickAction,
    line_offset: usize,
    hit_zones: &mut Vec<InlineHitZone>,
) {
    let w = display_width(&label);
    let col_start = u16::try_from(*cur_col).unwrap_or(u16::MAX);
    let col_end = u16::try_from(cur_col.saturating_add(w)).unwrap_or(u16::MAX);
    spans.push(ratatui::text::Span::styled(label, style));
    hit_zones.push(InlineHitZone {
        line_offset,
        col_start,
        col_end,
        action,
    });
    *cur_col = cur_col.saturating_add(w);
}

#[allow(clippy::cast_precision_loss)]
fn format_spill_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", (bytes as f64) / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", (bytes as f64) / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn tool_verb_label(tool_name: &str) -> &str {
    match tool_name {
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
        other => other,
    }
}

fn format_cmd_truncation_badge(entry: &TranscriptEntry, tool_name: &str) -> Option<String> {
    let (raw_lines, chars) = entry.command_summary_stats()?;
    let extra_lines = if raw_lines > 1 {
        raw_lines.saturating_sub(1)
    } else if matches!(tool_name, "shell_exec" | "shell_bg_start") {
        entry.raw_command_text().map_or(0, |cmd| {
            format_shell_command_lines(&cmd).len().saturating_sub(1)
        })
    } else {
        0
    };
    if extra_lines > 0 {
        Some(format!("[+{extra_lines}L · {chars}c]"))
    } else {
        Some(format!("[+{chars}c]"))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal 3-stage progressive tool execution renderer"
)]
#[allow(clippy::too_many_lines)]
fn render_tool_execution_progressive(
    out: &mut Vec<MetaLine>,
    hit_zones: &mut Vec<InlineHitZone>,
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    expand_level: ToolExpandLevel,
    in_fullscreen: bool,
    expand_cfg: &ExpandConfig,
) {
    let TranscriptEntry::ToolExecution {
        tool_name,
        header_summary,
        input,
        output_preview,
        spill_path,
        original_output_bytes,
        loaded_spill_output,
        is_error,
        duration_ms,
        ..
    } = entry
    else {
        return;
    };

    let effective_output = entry.effective_output();
    let is_spilled = spill_path.is_some() && loaded_spill_output.is_none();

    match expand_level {
        ToolExpandLevel::Collapsed => {
            render_tool_stage0_collapsed(
                out,
                hit_zones,
                entry,
                tool_name,
                header_summary,
                output_preview,
                effective_output,
                is_spilled,
                *original_output_bytes,
                *is_error,
                *duration_ms,
                width,
                theme,
                in_fullscreen,
                expand_cfg,
            );
        }
        ToolExpandLevel::Peek { output_limit } => {
            render_tool_stage1_peek(
                out,
                hit_zones,
                entry,
                tool_name,
                header_summary,
                input.as_ref(),
                output_preview,
                effective_output,
                is_spilled,
                *original_output_bytes,
                *is_error,
                *duration_ms,
                output_limit,
                width,
                theme,
                expand_cfg,
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "stage 0 collapsed tool card renderer"
)]
#[allow(clippy::too_many_lines)]
fn render_tool_stage0_collapsed(
    out: &mut Vec<MetaLine>,
    hit_zones: &mut Vec<InlineHitZone>,
    entry: &TranscriptEntry,
    tool_name: &str,
    header_summary: &str,
    output_preview: &str,
    effective_output: Option<&str>,
    is_spilled: bool,
    original_output_bytes: Option<usize>,
    is_error: bool,
    duration_ms: u64,
    width: u16,
    theme: &ThemePalette,
    in_fullscreen: bool,
    expand_cfg: &ExpandConfig,
) {
    use ratatui::text::{Line, Span};

    let (dot, dot_style) = if is_error {
        ("✗ ", theme.tool_err)
    } else {
        ("● ", theme.tool_ok)
    };
    let timing = if duration_ms > 0 {
        format!("  [{}]", format_duration_hundredths(duration_ms))
    } else {
        String::new()
    };
    let cmd_truncated = entry.is_command_truncated();
    let header_line_idx = out.len();
    let mut spans = Vec::new();
    let mut cur_col = 0usize;

    if in_fullscreen {
        push_span_col(&mut spans, &mut cur_col, "▸ ".to_owned(), theme.dim);
    }
    push_span_col(&mut spans, &mut cur_col, dot.to_owned(), dot_style);

    let cmd_badge = cmd_truncated
        .then(|| format_cmd_truncation_badge(entry, tool_name))
        .flatten();
    let suffix_w = if in_fullscreen && cmd_truncated {
        let badge_w = cmd_badge.as_deref().map_or(0, |b| display_width(b) + 1);
        display_width(&timing) + badge_w + display_width(" [Expand] [Inspect]")
    } else if !in_fullscreen && cmd_truncated {
        let chars = entry.command_summary_stats().map_or(0, |(_, c)| c);
        display_width(&timing) + display_width(&format!(" [+{chars}c · Ctrl+O inspect]"))
    } else {
        display_width(&timing)
    };
    let summary_budget = usize::from(width)
        .saturating_sub(cur_col.saturating_add(suffix_w))
        .max(12);
    let fitted_summary = truncate_str_to_width(header_summary, summary_budget);

    if let Some((verb, rest)) = fitted_summary.split_once('(') {
        push_span_col(&mut spans, &mut cur_col, verb.to_owned(), theme.accent);
        push_span_col(&mut spans, &mut cur_col, format!("({rest}"), theme.bold);
    } else {
        push_span_col(&mut spans, &mut cur_col, fitted_summary, theme.bold);
    }
    if !timing.is_empty() {
        push_span_col(&mut spans, &mut cur_col, timing, theme.tool_meta);
    }

    if in_fullscreen && cmd_truncated {
        if let Some(badge) = cmd_badge {
            push_span_col(&mut spans, &mut cur_col, format!(" {badge}"), theme.info);
        }
        push_span_col(&mut spans, &mut cur_col, " ".to_owned(), theme.dim);
        push_pill_span(
            &mut spans,
            &mut cur_col,
            "[Expand]".to_owned(),
            theme.key_hint,
            EntryClickAction::ToggleCollapse,
            header_line_idx,
            hit_zones,
        );
        push_span_col(&mut spans, &mut cur_col, " ".to_owned(), theme.dim);
        push_pill_span(
            &mut spans,
            &mut cur_col,
            "[Inspect]".to_owned(),
            theme.info,
            EntryClickAction::OpenDrawer,
            header_line_idx,
            hit_zones,
        );
    } else if !in_fullscreen && cmd_truncated {
        let chars = entry.command_summary_stats().map_or(0, |(_, c)| c);
        push_span_col(
            &mut spans,
            &mut cur_col,
            format!(" [+{chars}c · Ctrl+O inspect]"),
            theme.dim,
        );
    }
    push_hard_line(out, Line::from(spans));

    let cont = Span::styled("    ", theme.dim);
    let err_or_dim = if is_error { theme.error } else { theme.dim };

    if let Some(full) = effective_output {
        if matches!(tool_name, "edit_file" | "multi_edit") || looks_like_unified_diff(full) {
            let (diff_lines, hidden) =
                render_unified_diff_capped(full, Some(MAX_INLINE_DIFF_LINES), theme);
            extend_hard_lines(out, diff_lines);
            if hidden > 0 || is_spilled {
                push_stage0_truncation_footer(
                    out,
                    hit_zones,
                    hidden,
                    "diff line(s)",
                    is_spilled,
                    original_output_bytes,
                    in_fullscreen,
                    expand_cfg.peek_output_lines,
                    theme,
                );
            }
            return;
        }
        let lines: Vec<&str> = full.lines().collect();
        let shown = lines.len().min(MAX_INLINE_TOOL_OUTPUT_LINES);
        for (idx, line) in lines.iter().take(shown).enumerate() {
            let pfx = if idx == 0 { "  ⎿ " } else { "    " };
            out.extend(wrap_line_with_meta(
                &Line::from(Span::styled((*line).to_owned(), err_or_dim)),
                width,
                Some(Span::styled(pfx, theme.dim)),
                Some(&cont),
                false,
            ));
        }
        let hidden = lines.len().saturating_sub(shown);
        if hidden > 0 || is_spilled {
            push_stage0_truncation_footer(
                out,
                hit_zones,
                hidden,
                "line(s)",
                is_spilled,
                original_output_bytes,
                in_fullscreen,
                expand_cfg.peek_output_lines,
                theme,
            );
        }
    } else if !output_preview.trim().is_empty() {
        out.extend(wrap_line_with_meta(
            &Line::from(Span::styled(output_preview.to_owned(), err_or_dim)),
            width,
            Some(Span::styled("  ⎿ ", theme.dim)),
            Some(&cont),
            false,
        ));
    }
}

#[expect(clippy::too_many_arguments, reason = "stage 0 footer helper")]
fn push_stage0_truncation_footer(
    out: &mut Vec<MetaLine>,
    hit_zones: &mut Vec<InlineHitZone>,
    hidden: usize,
    unit: &str,
    is_spilled: bool,
    original_output_bytes: Option<usize>,
    in_fullscreen: bool,
    peek_output_lines: usize,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};

    let spill_tag = if is_spilled {
        original_output_bytes.map_or_else(
            || " · spilled".to_owned(),
            |b| format!(" · spilled {}", format_spill_bytes(b)),
        )
    } else {
        String::new()
    };

    if in_fullscreen {
        let line_idx = out.len();
        let mut spans = Vec::new();
        let mut cur_col = 0usize;
        let lead = if hidden > 0 {
            format!("  ▸ +{hidden} more {unit}{spill_tag}  ")
        } else {
            format!("  ▸ Output truncated{spill_tag}  ")
        };
        push_span_col(&mut spans, &mut cur_col, lead, theme.dim);
        push_pill_span(
            &mut spans,
            &mut cur_col,
            format!("[Peek +{peek_output_lines}]"),
            theme.key_hint,
            EntryClickAction::ToggleCollapse,
            line_idx,
            hit_zones,
        );
        push_span_col(&mut spans, &mut cur_col, "  ".to_owned(), theme.dim);
        push_pill_span(
            &mut spans,
            &mut cur_col,
            "[Inspect]".to_owned(),
            theme.info,
            EntryClickAction::OpenDrawer,
            line_idx,
            hit_zones,
        );
        push_hard_line(out, Line::from(spans));
    } else {
        let msg = if hidden > 0 {
            format!("    … +{hidden} more {unit}{spill_tag} (Ctrl+O inspect · /fs interactive)")
        } else {
            format!("    … output truncated{spill_tag} (Ctrl+O inspect · /fs interactive)")
        };
        push_hard_line(out, Line::from(Span::styled(msg, theme.dim)));
    }
}

#[expect(clippy::too_many_arguments, reason = "stage 1 peek tool card renderer")]
#[allow(clippy::too_many_lines)]
fn render_tool_stage1_peek(
    out: &mut Vec<MetaLine>,
    hit_zones: &mut Vec<InlineHitZone>,
    entry: &TranscriptEntry,
    tool_name: &str,
    header_summary: &str,
    input: Option<&Value>,
    output_preview: &str,
    effective_output: Option<&str>,
    is_spilled: bool,
    original_output_bytes: Option<usize>,
    is_error: bool,
    duration_ms: u64,
    output_limit: usize,
    width: u16,
    theme: &ThemePalette,
    expand_cfg: &ExpandConfig,
) {
    use ratatui::text::{Line, Span};

    let (dot, dot_style) = if is_error {
        ("✗ ", theme.tool_err)
    } else {
        ("● ", theme.tool_ok)
    };
    let status_word = if is_error { "error" } else { "ok" };
    let status_style = if is_error {
        theme.tool_err
    } else {
        theme.tool_ok
    };
    let has_cmd = entry.raw_command_text().is_some();

    // Header bar: ▾ ● Bash · <cwd> · <status> · <elapsed>   [Copy cmd] [Inspect] [Collapse]
    let header_line_idx = out.len();
    let mut header_spans = Vec::new();
    let mut cur_col = 0usize;
    push_span_col(&mut header_spans, &mut cur_col, "▾ ".to_owned(), theme.dim);
    push_span_col(&mut header_spans, &mut cur_col, dot.to_owned(), dot_style);

    let pills_w = if has_cmd {
        display_width("  [Copy cmd] [Inspect] [Collapse]")
    } else {
        display_width("  [Inspect] [Collapse]")
    };
    let mut meta_parts = Vec::new();
    if let Some(cwd) = input
        .and_then(|v| v.get("cwd"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        meta_parts.push(truncate_str_to_width(cwd, 20));
    }
    let elapsed_part = (duration_ms > 0).then(|| format_duration_hundredths(duration_ms));
    let meta_tail_w = meta_parts
        .iter()
        .map(|m| display_width(m) + 3)
        .sum::<usize>()
        + display_width(status_word)
        + 3
        + elapsed_part.as_deref().map_or(0, |e| display_width(e) + 3);

    let title_text = if matches!(tool_name, "shell_exec" | "shell_bg_start") {
        tool_verb_label(tool_name).to_owned()
    } else {
        header_summary.to_owned()
    };
    let title_budget = usize::from(width)
        .saturating_sub(cur_col + meta_tail_w + pills_w)
        .max(8);
    let fitted_title = truncate_str_to_width(&title_text, title_budget);
    if let Some((verb, rest)) = fitted_title.split_once('(') {
        push_span_col(
            &mut header_spans,
            &mut cur_col,
            verb.to_owned(),
            theme.accent,
        );
        push_span_col(
            &mut header_spans,
            &mut cur_col,
            format!("({rest}"),
            theme.bold,
        );
    } else {
        push_span_col(&mut header_spans, &mut cur_col, fitted_title, theme.accent);
    }
    for part in meta_parts {
        push_span_col(
            &mut header_spans,
            &mut cur_col,
            format!(" · {part}"),
            theme.dim,
        );
    }
    push_span_col(&mut header_spans, &mut cur_col, " · ".to_owned(), theme.dim);
    push_span_col(
        &mut header_spans,
        &mut cur_col,
        status_word.to_owned(),
        status_style,
    );
    if let Some(el) = elapsed_part {
        push_span_col(
            &mut header_spans,
            &mut cur_col,
            format!(" · {el}"),
            theme.tool_meta,
        );
    }

    push_span_col(&mut header_spans, &mut cur_col, "  ".to_owned(), theme.dim);
    if has_cmd {
        push_pill_span(
            &mut header_spans,
            &mut cur_col,
            "[Copy cmd]".to_owned(),
            theme.key_hint,
            EntryClickAction::CopyCommand,
            header_line_idx,
            hit_zones,
        );
        push_span_col(&mut header_spans, &mut cur_col, " ".to_owned(), theme.dim);
    }
    push_pill_span(
        &mut header_spans,
        &mut cur_col,
        "[Inspect]".to_owned(),
        theme.info,
        EntryClickAction::OpenDrawer,
        header_line_idx,
        hit_zones,
    );
    push_span_col(&mut header_spans, &mut cur_col, " ".to_owned(), theme.dim);
    push_pill_span(
        &mut header_spans,
        &mut cur_col,
        "[Collapse]".to_owned(),
        theme.dim,
        EntryClickAction::ToggleCollapse,
        header_line_idx,
        hit_zones,
    );
    push_hard_line(out, Line::from(header_spans));

    // Command / input section (capped at expand_cfg.peek_command_lines)
    if let Some(val) = input {
        render_tool_input_peek(
            out,
            hit_zones,
            tool_name,
            val,
            effective_output.is_some(),
            width,
            theme,
            expand_cfg.peek_command_lines,
        );
    }

    // Output section (capped at output_limit)
    let cont = Span::styled("    ", theme.dim);
    let err_or_dim = if is_error { theme.error } else { theme.dim };
    let mut total_output_lines = 0usize;
    let mut remaining_output_lines = 0usize;

    if let Some(full) = effective_output {
        if matches!(tool_name, "edit_file" | "multi_edit") || looks_like_unified_diff(full) {
            let (diff_lines, hidden) = render_unified_diff_capped(full, Some(output_limit), theme);
            total_output_lines = diff_lines.len().saturating_add(hidden);
            remaining_output_lines = hidden;
            extend_hard_lines(out, diff_lines);
        } else {
            let lines: Vec<&str> = full.lines().collect();
            total_output_lines = lines.len();
            let shown = total_output_lines.min(output_limit);
            remaining_output_lines = total_output_lines.saturating_sub(shown);
            for (idx, line) in lines.iter().take(shown).enumerate() {
                let pfx = if idx == 0 { "  ⎿ " } else { "    " };
                out.extend(wrap_line_with_meta(
                    &Line::from(Span::styled((*line).to_owned(), err_or_dim)),
                    width,
                    Some(Span::styled(pfx, theme.dim)),
                    Some(&cont),
                    false,
                ));
            }
        }
    } else if !output_preview.trim().is_empty() {
        total_output_lines = 1;
        out.extend(wrap_line_with_meta(
            &Line::from(Span::styled(output_preview.to_owned(), err_or_dim)),
            width,
            Some(Span::styled("  ⎿ ", theme.dim)),
            Some(&cont),
            false,
        ));
    }

    // Stage 1 footer action bar
    let footer_line_idx = out.len();
    let mut f_spans = Vec::new();
    let mut f_col = 0usize;
    push_span_col(&mut f_spans, &mut f_col, "    ".to_owned(), theme.dim);

    let max_peek = expand_cfg.peek_output_max_lines;
    let step = expand_cfg.peek_output_step;
    let has_output_copy = entry.output_copy_text().is_some();

    if remaining_output_lines > 0 && output_limit < max_peek {
        let next_step = step
            .min(max_peek.saturating_sub(output_limit))
            .min(remaining_output_lines);
        push_pill_span(
            &mut f_spans,
            &mut f_col,
            format!("[+{next_step} more ({remaining_output_lines} left)]"),
            theme.key_hint,
            EntryClickAction::PeekMoreOutput,
            footer_line_idx,
            hit_zones,
        );
        push_span_col(&mut f_spans, &mut f_col, " ".to_owned(), theme.dim);
        push_pill_span(
            &mut f_spans,
            &mut f_col,
            "[Open Drawer]".to_owned(),
            theme.info,
            EntryClickAction::OpenDrawer,
            footer_line_idx,
            hit_zones,
        );
    } else if remaining_output_lines > 0 || is_spilled {
        let drawer_label = if is_spilled {
            original_output_bytes.map_or_else(
                || "[Open Drawer (spilled)]".to_owned(),
                |b| format!("[Open Drawer (all · {})]", format_spill_bytes(b)),
            )
        } else {
            format!("[Open Drawer (all {total_output_lines} lines)]")
        };
        push_pill_span(
            &mut f_spans,
            &mut f_col,
            drawer_label,
            theme.info,
            EntryClickAction::OpenDrawer,
            footer_line_idx,
            hit_zones,
        );
    } else {
        push_pill_span(
            &mut f_spans,
            &mut f_col,
            "[Open Drawer]".to_owned(),
            theme.info,
            EntryClickAction::OpenDrawer,
            footer_line_idx,
            hit_zones,
        );
    }

    if has_output_copy {
        push_span_col(&mut f_spans, &mut f_col, " ".to_owned(), theme.dim);
        push_pill_span(
            &mut f_spans,
            &mut f_col,
            "[Copy output]".to_owned(),
            theme.key_hint,
            EntryClickAction::CopyOutput,
            footer_line_idx,
            hit_zones,
        );
    }
    push_span_col(&mut f_spans, &mut f_col, " ".to_owned(), theme.dim);
    push_pill_span(
        &mut f_spans,
        &mut f_col,
        "[Collapse]".to_owned(),
        theme.dim,
        EntryClickAction::ToggleCollapse,
        footer_line_idx,
        hit_zones,
    );
    push_hard_line(out, Line::from(f_spans));
}

#[expect(clippy::too_many_arguments, reason = "stage 1 bounded input renderer")]
fn render_tool_input_peek(
    out: &mut Vec<MetaLine>,
    hit_zones: &mut Vec<InlineHitZone>,
    tool_name: &str,
    input: &Value,
    has_output: bool,
    width: u16,
    theme: &ThemePalette,
    max_cmd_lines: usize,
) {
    let cap = max_cmd_lines.max(3);
    let mut raw_lines: Vec<ratatui::text::Line<'static>> = Vec::new();
    match tool_name {
        "shell_exec" | "shell_bg_start" => {
            render_shell_input_peek(&mut raw_lines, input, width, theme);
        }
        "spawn_subagent" => render_subagent_input_details(&mut raw_lines, input, width, theme),
        "edit_file" | "multi_edit" => {
            render_edit_input_details(&mut raw_lines, input, has_output, width, theme);
        }
        "write_file" => render_write_input_details(&mut raw_lines, input, has_output, width, theme),
        _ => {
            if input.as_object().is_none_or(|m| !m.is_empty()) {
                let (pretty, _) = format_bounded_pretty_json(input);
                for line in pretty.lines().take(cap.saturating_add(16)) {
                    push_input_line(&mut raw_lines, line, theme.tool_meta, width, theme);
                }
            }
        }
    }

    if raw_lines.len() <= cap {
        push_input_meta_lines(out, raw_lines);
        return;
    }

    let head_n = cap.saturating_sub(2).max(1);
    let tail_n = 2usize.min(raw_lines.len().saturating_sub(head_n));
    let omitted = raw_lines.len().saturating_sub(head_n + tail_n);

    push_input_meta_lines(out, raw_lines[..head_n].to_vec());

    // Middle omitted indicator with clickable [Open Drawer] pill
    let mid_idx = out.len();
    let mut mid_spans = Vec::new();
    let mut mid_col = 0usize;
    push_span_col(&mut mid_spans, &mut mid_col, "  │ ".to_owned(), theme.dim);
    push_span_col(
        &mut mid_spans,
        &mut mid_col,
        format!("… +{omitted} more cmd line(s)  "),
        theme.dim,
    );
    push_pill_span(
        &mut mid_spans,
        &mut mid_col,
        "[Open Drawer]".to_owned(),
        theme.info,
        EntryClickAction::OpenDrawer,
        mid_idx,
        hit_zones,
    );
    out.push((
        ratatui::text::Line::from(mid_spans),
        VisualLineMeta {
            soft_wrap_next: false,
            gutter_spans: 1,
            gutter_width: display_width("  │ "),
        },
    ));

    let tail_start = raw_lines.len().saturating_sub(tail_n);
    push_input_meta_lines(out, raw_lines[tail_start..].to_vec());
}

fn push_input_meta_lines(out: &mut Vec<MetaLine>, lines: Vec<ratatui::text::Line<'static>>) {
    for line in lines {
        let gutter_w = line
            .spans
            .first()
            .filter(|s| s.content.as_ref() == "  │ ")
            .map_or(0, |s| display_width(s.content.as_ref()));
        out.push((
            line,
            VisualLineMeta {
                soft_wrap_next: false,
                gutter_spans: usize::from(gutter_w > 0),
                gutter_width: gutter_w,
            },
        ));
    }
}

fn render_shell_input_peek(
    out: &mut Vec<ratatui::text::Line<'static>>,
    input: &Value,
    width: u16,
    theme: &ThemePalette,
) {
    let Some(cmd) = input.get("command").and_then(Value::as_str) else {
        return;
    };
    if input.get("allow_network").and_then(Value::as_bool) == Some(true) {
        push_input_line(out, "allow_network: true", theme.warn, width, theme);
    }
    let formatted = format_shell_command_lines(cmd);
    for (idx, line) in formatted.iter().enumerate() {
        let pfx = if idx == 0 { "$ " } else { "  " };
        push_input_line(
            out,
            &format!("{pfx}{line}"),
            theme.shell_accent,
            width,
            theme,
        );
    }
}

struct BoundedJsonWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl std::io::Write for BoundedJsonWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let rem = self.limit.saturating_sub(self.buf.len());
        if rem == 0 {
            self.truncated = true;
            return Err(std::io::Error::other("bounded json limit reached"));
        }
        let take = data.len().min(rem);
        self.buf.extend_from_slice(&data[..take]);
        if take < data.len() {
            self.truncated = true;
            return Err(std::io::Error::other("bounded json limit reached"));
        }
        Ok(take)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn format_bounded_pretty_json_with_limit(input: &Value, limit: usize) -> (String, bool) {
    let mut writer = BoundedJsonWriter {
        buf: Vec::with_capacity(1024),
        limit,
        truncated: false,
    };
    let _ = serde_json::to_writer_pretty(&mut writer, input);
    let truncated = writer.truncated;
    let text = String::from_utf8_lossy(&writer.buf).into_owned();
    (text, truncated)
}

fn format_bounded_pretty_json(input: &Value) -> (String, bool) {
    format_bounded_pretty_json_with_limit(input, MAX_PRETTY_JSON_BYTES)
}

fn push_input_line(
    out: &mut Vec<ratatui::text::Line<'static>>,
    text: &str,
    style: ratatui::style::Style,
    width: u16,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};
    let rail = Span::styled("  │ ", theme.dim);
    let capped = if text.len() > MAX_EXPANDED_INPUT_LINE_BYTES {
        let end = medal_protocol::floor_char_boundary(text, MAX_EXPANDED_INPUT_LINE_BYTES);
        format!("{}…", &text[..end])
    } else {
        text.to_owned()
    };
    let safe = escape_untrusted_text(&capped);
    out.extend(wrap_line(
        &Line::from(Span::styled(safe, style)),
        width,
        Some(rail.clone()),
        Some(&rail),
    ));
}

fn render_subagent_input_details(
    out: &mut Vec<ratatui::text::Line<'static>>,
    input: &Value,
    width: u16,
    theme: &ThemePalette,
) {
    let mode = if input.get("read_only").and_then(Value::as_bool) == Some(false) {
        "standard (rw)"
    } else {
        "read-only"
    };
    let model = input
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("inherit");
    let effort = input
        .get("effort")
        .and_then(Value::as_str)
        .unwrap_or("inherit");
    push_input_line(
        out,
        &format!("subagent · mode={mode} · model={model} · effort={effort}"),
        theme.info,
        width,
        theme,
    );
    if let Some(prompt) = input
        .get("prompt")
        .or_else(|| input.get("task"))
        .and_then(Value::as_str)
    {
        for line in prompt.lines().take(64) {
            push_input_line(out, line, theme.normal, width, theme);
        }
    }
}

fn render_edit_input_details(
    out: &mut Vec<ratatui::text::Line<'static>>,
    input: &Value,
    has_output: bool,
    width: u16,
    theme: &ThemePalette,
) {
    if let Some(path) = input.get("path").and_then(Value::as_str) {
        let label = if let Some(edits) = input.get("edits").and_then(Value::as_array) {
            format!("path: {path} ({} edit(s))", edits.len())
        } else {
            format!("path: {path}")
        };
        push_input_line(out, &label, theme.dim, width, theme);
    }
    if !has_output
        && let (Some(old), Some(new)) = (
            input.get("old_text").and_then(Value::as_str),
            input.get("new_text").and_then(Value::as_str),
        )
    {
        push_input_line(
            out,
            &format!(
                "replace {} line(s) -> {} line(s)",
                old.lines().count(),
                new.lines().count()
            ),
            theme.tool_meta,
            width,
            theme,
        );
    }
}

fn render_write_input_details(
    out: &mut Vec<ratatui::text::Line<'static>>,
    input: &Value,
    has_output: bool,
    width: u16,
    theme: &ThemePalette,
) {
    if let Some(path) = input.get("path").and_then(Value::as_str) {
        let stats = input
            .get("content")
            .and_then(Value::as_str)
            .map_or_else(String::new, |c| {
                format!(" ({} bytes, {} lines)", c.len(), c.lines().count())
            });
        push_input_line(
            out,
            &format!("write: {path}{stats}"),
            theme.info,
            width,
            theme,
        );
    }
    if !has_output && let Some(content) = input.get("content").and_then(Value::as_str) {
        for (idx, line) in content.lines().take(64).enumerate() {
            push_input_line(
                out,
                &format!("{:>4} | {line}", idx + 1),
                theme.diff_add,
                width,
                theme,
            );
        }
    }
}

fn render_local_shell(
    out: &mut Vec<MetaLine>,
    command: &str,
    exit_code: Option<i32>,
    notice: Option<&str>,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};
    let status = match exit_code {
        Some(0) => Span::styled(" [exit 0]", theme.tool_ok),
        Some(code) => Span::styled(format!(" [exit {code}]"), theme.tool_err),
        None => Span::styled(" [interrupted]", theme.warn),
    };
    push_hard_line(
        out,
        Line::from(vec![
            Span::styled("! ", theme.shell_accent),
            Span::styled(command.to_owned(), theme.bold),
            status,
        ]),
    );
    if let Some(msg) = notice {
        push_hard_line(
            out,
            Line::from(Span::styled(format!("  ⎿ {msg}"), theme.dim)),
        );
    }
}

#[expect(clippy::too_many_arguments, reason = "internal entry render helper")]
#[allow(clippy::too_many_lines)]
fn render_command_report(
    out: &mut Vec<MetaLine>,
    hit_zones: &mut Vec<InlineHitZone>,
    title: &str,
    body: &str,
    is_diff: bool,
    width: u16,
    theme: &ThemePalette,
    expand_level: ToolExpandLevel,
    in_fullscreen: bool,
    expand_cfg: &ExpandConfig,
) {
    use ratatui::text::{Line, Span};
    let is_peek = matches!(expand_level, ToolExpandLevel::Peek { .. });
    let header_idx = out.len();
    let mut h_spans = Vec::new();
    let mut h_col = 0usize;
    let marker = if in_fullscreen {
        if is_peek { "▾ " } else { "▸ " }
    } else {
        ""
    };
    push_span_col(
        &mut h_spans,
        &mut h_col,
        format!("{marker}── {title} ──"),
        theme.info,
    );
    if in_fullscreen && is_peek {
        push_span_col(&mut h_spans, &mut h_col, "  ".to_owned(), theme.dim);
        push_pill_span(
            &mut h_spans,
            &mut h_col,
            "[Inspect]".to_owned(),
            theme.info,
            EntryClickAction::OpenDrawer,
            header_idx,
            hit_zones,
        );
        push_span_col(&mut h_spans, &mut h_col, " ".to_owned(), theme.dim);
        push_pill_span(
            &mut h_spans,
            &mut h_col,
            "[Collapse]".to_owned(),
            theme.dim,
            EntryClickAction::ToggleCollapse,
            header_idx,
            hit_zones,
        );
    }
    push_hard_line(out, Line::from(h_spans));

    let base_limit: usize = if is_diff { 120 } else { 80 };
    let max_limit = base_limit.saturating_add(
        expand_cfg
            .peek_output_max_lines
            .max(expand_cfg.peek_output_step),
    );
    let limit = match expand_level {
        ToolExpandLevel::Collapsed => base_limit,
        ToolExpandLevel::Peek { output_limit } => {
            output_limit.max(base_limit.saturating_add(expand_cfg.peek_output_step))
        }
    };

    let (hidden, total_lines) = if is_diff {
        let (diff_lines, hidden) = render_unified_diff_capped(body, Some(limit), theme);
        let total = diff_lines.len().saturating_add(hidden);
        extend_hard_lines(out, diff_lines);
        (hidden, total)
    } else {
        let lines: Vec<&str> = body.lines().collect();
        let total = lines.len();
        let shown = total.min(limit);
        let pad = Span::raw("  ");
        for line in lines.iter().take(shown) {
            out.extend(wrap_line_with_meta(
                &Line::from(Span::styled((*line).to_owned(), theme.normal)),
                width,
                Some(pad.clone()),
                Some(&pad),
                false,
            ));
        }
        (total.saturating_sub(shown), total)
    };

    if hidden > 0 {
        let unit = if is_diff { "diff line(s)" } else { "line(s)" };
        if in_fullscreen {
            let f_idx = out.len();
            let mut f_spans = Vec::new();
            let mut f_col = 0usize;
            if is_peek {
                push_span_col(&mut f_spans, &mut f_col, "  ".to_owned(), theme.dim);
                if limit < max_limit {
                    let next_step = expand_cfg
                        .peek_output_step
                        .min(max_limit.saturating_sub(limit))
                        .min(hidden);
                    if next_step > 0 {
                        push_pill_span(
                            &mut f_spans,
                            &mut f_col,
                            format!("[+{next_step} more ({hidden} left)]"),
                            theme.key_hint,
                            EntryClickAction::PeekMoreOutput,
                            f_idx,
                            hit_zones,
                        );
                        push_span_col(&mut f_spans, &mut f_col, " ".to_owned(), theme.dim);
                    }
                }
                push_pill_span(
                    &mut f_spans,
                    &mut f_col,
                    format!("[Open Drawer (all {total_lines} lines)]"),
                    theme.info,
                    EntryClickAction::OpenDrawer,
                    f_idx,
                    hit_zones,
                );
                push_span_col(&mut f_spans, &mut f_col, " ".to_owned(), theme.dim);
                push_pill_span(
                    &mut f_spans,
                    &mut f_col,
                    "[Collapse]".to_owned(),
                    theme.dim,
                    EntryClickAction::ToggleCollapse,
                    f_idx,
                    hit_zones,
                );
            } else {
                push_span_col(
                    &mut f_spans,
                    &mut f_col,
                    format!("  ▸ +{hidden} more {unit}  "),
                    theme.dim,
                );
                push_pill_span(
                    &mut f_spans,
                    &mut f_col,
                    "[Expand]".to_owned(),
                    theme.key_hint,
                    EntryClickAction::ToggleCollapse,
                    f_idx,
                    hit_zones,
                );
                push_span_col(&mut f_spans, &mut f_col, "  ".to_owned(), theme.dim);
                push_pill_span(
                    &mut f_spans,
                    &mut f_col,
                    "[Inspect]".to_owned(),
                    theme.info,
                    EntryClickAction::OpenDrawer,
                    f_idx,
                    hit_zones,
                );
            }
            push_hard_line(out, Line::from(f_spans));
        } else {
            push_hard_line(
                out,
                Line::from(Span::styled(
                    format!("  … +{hidden} more {unit} (Ctrl+O inspect · /fs interactive)"),
                    theme.dim,
                )),
            );
        }
    }
}

fn context_ring_icon(pct: u8) -> &'static str {
    match pct {
        0 => "○",
        1..=30 => "◔",
        31..=60 => "◑",
        61..=89 => "◕",
        _ => "●",
    }
}

fn push_bar_segment(
    spans: &mut Vec<ratatui::text::Span<'static>>,
    count: usize,
    glyph: &str,
    style: ratatui::style::Style,
) {
    if count > 0 {
        spans.push(ratatui::text::Span::styled(glyph.repeat(count), style));
    }
}

pub(crate) fn allocate_stacked_cells<const N: usize>(
    counts: &[u64; N],
    total_cells: usize,
) -> [usize; N] {
    let mut out = [0usize; N];
    let sum: u64 = counts.iter().copied().sum();
    if total_cells == 0 || sum == 0 {
        return out;
    }
    let nonzero = counts.iter().filter(|&&v| v > 0).count();
    let give_floor = total_cells >= nonzero;
    let mut remaining = total_cells;
    if give_floor {
        for (idx, &val) in counts.iter().enumerate() {
            if val > 0 {
                out[idx] = 1;
            }
        }
        remaining = remaining.saturating_sub(nonzero);
    }
    if remaining == 0 {
        return out;
    }

    let sum_128 = u128::from(sum);
    let rem_128 = remaining as u128;
    let mut rems: [(usize, u128); N] = [(0, 0); N];
    let mut extra_used = 0usize;
    for (idx, &val) in counts.iter().enumerate() {
        if val == 0 {
            rems[idx] = (idx, 0);
            continue;
        }
        let num = u128::from(val) * rem_128;
        let base = usize::try_from(num / sum_128).unwrap_or(remaining);
        out[idx] = out[idx].saturating_add(base);
        extra_used = extra_used.saturating_add(base);
        rems[idx] = (idx, num % sum_128);
    }

    if extra_used < remaining {
        rems.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (idx, _) in rems {
            if extra_used >= remaining {
                break;
            }
            if counts[idx] > 0 {
                out[idx] += 1;
                extra_used += 1;
            }
        }
    }
    out
}

fn render_context_report(
    out: &mut Vec<MetaLine>,
    bd: &ContextBreakdown,
    width: u16,
    theme: &ThemePalette,
) {
    let mut lines = Vec::new();
    render_context_report_lines(&mut lines, bd, width, theme);
    extend_hard_lines(out, lines);
}

fn render_context_report_lines(
    out: &mut Vec<ratatui::text::Line<'static>>,
    bd: &ContextBreakdown,
    width: u16,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};

    let ring_style = if bd.utilization_percent >= 85 {
        theme.ctx_danger
    } else if bd.utilization_percent >= 70 {
        theme.ctx_warn
    } else {
        theme.ctx_ok
    };

    let bar_w = usize::from(width).saturating_sub(40).clamp(8, 24);
    let total_w = bd.context_window.max(1);
    let used_tokens = bd
        .system_prompt_tokens
        .saturating_add(bd.tools_tokens)
        .saturating_add(bd.compaction_summary_tokens)
        .saturating_add(bd.messages_tokens);
    let total_filled = if used_tokens == 0 {
        0
    } else if used_tokens >= total_w {
        bar_w
    } else {
        let scaled = u128::from(used_tokens) * (bar_w as u128) / u128::from(total_w);
        usize::try_from(scaled)
            .unwrap_or(bar_w)
            .clamp(1, bar_w.saturating_sub(1))
    };
    let [sys_c, tool_c, sum_c, msg_c] = allocate_stacked_cells(
        &[
            bd.system_prompt_tokens,
            bd.tools_tokens,
            bd.compaction_summary_tokens,
            bd.messages_tokens,
        ],
        total_filled,
    );
    let free_c = bar_w.saturating_sub(sys_c + tool_c + sum_c + msg_c);
    let [
        (sys_g, sys_st),
        (tool_g, tool_st),
        (sum_g, sum_st),
        (msg_g, msg_st),
    ] = context_segment_styles(theme);

    let mut header = vec![
        Span::styled("Context budget ", theme.bold),
        Span::styled(
            format!("{} ", context_ring_icon(bd.utilization_percent)),
            ring_style,
        ),
        Span::styled("[", theme.gauge_track),
    ];
    push_bar_segment(&mut header, sys_c, sys_g, sys_st);
    push_bar_segment(&mut header, tool_c, tool_g, tool_st);
    push_bar_segment(&mut header, sum_c, sum_g, sum_st);
    push_bar_segment(&mut header, msg_c, msg_g, msg_st);
    push_bar_segment(&mut header, free_c, "░", theme.gauge_track);
    header.push(Span::styled("]", theme.gauge_track));
    header.push(Span::styled(
        format!(
            " {}% ({} / {} · compact_at={} · {})",
            bd.utilization_percent,
            format_compact_tokens(bd.total_estimated_tokens),
            format_compact_tokens(bd.context_window),
            format_compact_tokens(bd.compaction_trigger_tokens),
            bd.estimate_source.label(),
        ),
        theme.normal,
    ));
    let cont = Span::raw("  ");
    out.extend(wrap_line(&Line::from(header), width, None, Some(&cont)));
    out.extend(wrap_line(
        &context_legend_line(bd, theme),
        width,
        None,
        Some(&cont),
    ));
    if bd.needs_compaction {
        out.push(Line::from(Span::styled(
            "  note: context at or above compaction trigger; /compact recommended",
            theme.warn,
        )));
    }
}

fn context_segment_styles(theme: &ThemePalette) -> [(&'static str, ratatui::style::Style); 4] {
    if theme.use_color {
        [
            ("█", theme.info),
            ("█", theme.card_title),
            ("▓", theme.token_cache),
            ("█", theme.token_out),
        ]
    } else {
        [
            ("█", theme.bold),
            ("▓", theme.normal),
            ("▒", theme.dim),
            ("▪", theme.normal),
        ]
    }
}

fn context_legend_line(
    bd: &ContextBreakdown,
    theme: &ThemePalette,
) -> ratatui::text::Line<'static> {
    use ratatui::text::{Line, Span};
    let [
        (sys_g, sys_st),
        (tool_g, tool_st),
        (sum_g, sum_st),
        (msg_g, msg_st),
    ] = context_segment_styles(theme);
    Line::from(vec![
        Span::styled(format!("  {sys_g} "), sys_st),
        Span::styled(
            format!(
                "system: {}  ",
                format_compact_tokens(bd.system_prompt_tokens)
            ),
            theme.dim,
        ),
        Span::styled(format!("{tool_g} "), tool_st),
        Span::styled(
            format!("tools: {}  ", format_compact_tokens(bd.tools_tokens)),
            theme.dim,
        ),
        Span::styled(format!("{sum_g} "), sum_st),
        Span::styled(
            format!(
                "summary: {}  ",
                format_compact_tokens(bd.compaction_summary_tokens)
            ),
            theme.dim,
        ),
        Span::styled(format!("{msg_g} "), msg_st),
        Span::styled(
            format!(
                "messages: {} ({} msgs / {} branch / {} dag)",
                format_compact_tokens(bd.messages_tokens),
                bd.active_message_count,
                bd.active_entry_count,
                bd.total_dag_entries
            ),
            theme.dim,
        ),
    ])
}

fn render_notice(
    out: &mut Vec<MetaLine>,
    text: &str,
    is_error: bool,
    width: u16,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};
    let prefix = if is_error { "[error] " } else { "[medal] " };
    let style = if is_error { theme.error } else { theme.info };
    let cont = Span::styled("  ", style);
    for line in text.lines() {
        out.extend(wrap_line_with_meta(
            &Line::from(Span::styled(format!("{prefix}{line}"), style)),
            width,
            None,
            Some(&cont),
            false,
        ));
    }
}

fn render_setup_card(
    out: &mut Vec<MetaLine>,
    title: &str,
    items: &[(String, String)],
    hint: &str,
    width: u16,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};

    let mut spans = vec![Span::styled(format!("  {title}"), theme.warn)];
    for (_, text) in items {
        spans.push(Span::styled(format!("  {text}"), theme.dim));
    }
    if !hint.is_empty() {
        spans.push(Span::styled(format!("  {hint}"), theme.dim));
    }
    push_hard_line(
        out,
        crate::wrap::truncate_line_to_width(&Line::from(spans), width),
    );
}

#[allow(clippy::cast_precision_loss)]
fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

fn render_turn_summary(
    out: &mut Vec<MetaLine>,
    stop_reason: StopReason,
    usage: TokenUsage,
    duration_ms: u64,
    estimated_cost_usd: Option<f64>,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};
    let total_in = usage.total_input_tokens();
    let hit_pct = usage
        .cache_read_tokens
        .saturating_mul(100)
        .checked_div(total_in)
        .unwrap_or(0);
    let dur = format_duration_tenths(duration_ms);
    let mut summary = format!(
        "── {stop_reason:?} · {dur} · in {} ({hit_pct}% cached) · out {}",
        format_compact_tokens(total_in),
        format_compact_tokens(usage.output_tokens)
    );
    if let Some(usd) = estimated_cost_usd {
        let _ = write!(summary, " · ~${usd:.4}");
    }
    summary.push_str(" ──");
    push_hard_line(out, Line::from(Span::styled(summary, theme.dim)));
}

fn format_duration_tenths(duration_ms: u64) -> String {
    let tenths = duration_ms / 100;
    format!("{}.{}s", tenths / 10, tenths % 10)
}

fn format_duration_hundredths(duration_ms: u64) -> String {
    let hundredths = duration_ms / 10;
    format!("{}.{:02}s", hundredths / 100, hundredths % 100)
}

/// 从持久化活跃分支 [`SessionEntry`] 列表重建 Transcript 历史（用于 `--resume` / `/resume` / `/fork`）。
pub fn hydrate_from_entries(
    entries: &[SessionEntry],
    pricing: Option<ModelPricing>,
) -> Vec<TranscriptEntry> {
    let mut out = Vec::new();
    let mut pending_tools: HashMap<String, (String, Option<Value>)> = HashMap::new();

    for entry in entries {
        match &entry.payload {
            EntryPayload::UserMessage { content } => hydrate_user_message(&mut out, content),
            EntryPayload::AssistantMessage {
                content,
                usage,
                stop_reason,
                ..
            } => {
                hydrate_assistant_message(
                    &mut out,
                    &mut pending_tools,
                    content,
                    *usage,
                    *stop_reason,
                    pricing,
                );
            }
            EntryPayload::ToolResults { results, .. } => {
                hydrate_tool_results(&mut out, &mut pending_tools, results);
            }
            EntryPayload::CompactionCheckpoint {
                estimated_tokens,
                original_entry_count,
                ..
            } => out.push(TranscriptEntry::Notice {
                text: format!(
                    "compacted {original_entry_count} entries (~{estimated_tokens} summary tokens)"
                ),
                is_error: false,
            }),
            EntryPayload::ModelChanged {
                previous, current, ..
            } => {
                out.push(TranscriptEntry::Notice {
                    text: format!("model: {previous} -> {current}"),
                    is_error: false,
                });
            }
            EntryPayload::ThinkingChanged { thinking } => {
                let desc = thinking.effort.map_or("disabled", ReasoningEffort::as_str);
                out.push(TranscriptEntry::Notice {
                    text: format!("thinking effort: {desc}"),
                    is_error: false,
                });
            }
            EntryPayload::PolicyModeChanged { previous, current } => {
                out.push(TranscriptEntry::Notice {
                    text: format!("policy mode: {previous:?} -> {current:?}"),
                    is_error: false,
                });
            }
            EntryPayload::SessionRenamed { title } => out.push(TranscriptEntry::Notice {
                text: format!("session title: {title}"),
                is_error: false,
            }),
            _ => {}
        }
    }
    out
}

fn hydrate_user_message(out: &mut Vec<TranscriptEntry>, content: &[ContentBlock]) {
    let mut text = String::new();
    for block in content {
        if let ContentBlock::Text { text: t } = block {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(t);
        }
    }
    if !text.trim().is_empty() {
        out.push(TranscriptEntry::UserMessage {
            text,
            attachments: Vec::new(),
        });
    }
}

fn hydrate_assistant_message(
    out: &mut Vec<TranscriptEntry>,
    pending_tools: &mut HashMap<String, (String, Option<Value>)>,
    content: &[ContentBlock],
    usage: TokenUsage,
    stop_reason: StopReason,
    pricing: Option<ModelPricing>,
) {
    for block in content {
        match block {
            ContentBlock::Thinking { text, redacted, .. }
                if !*redacted && !text.trim().is_empty() =>
            {
                out.push(TranscriptEntry::Thinking {
                    line_count: text.lines().count().max(1),
                    text: text.clone(),
                    duration_ms: 0,
                });
            }
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                out.push(TranscriptEntry::AssistantMarkdown {
                    markdown: text.clone(),
                });
            }
            ContentBlock::ToolUse { id, name, input } => {
                pending_tools.insert(id.to_string(), (name.clone(), Some(input.clone())));
            }
            _ => {}
        }
    }
    if stop_reason != StopReason::ToolUse {
        let estimated_cost_usd = pricing.map(|p| p.estimate_cost_usd(usage));
        out.push(TranscriptEntry::TurnSummary {
            stop_reason,
            usage,
            duration_ms: 0,
            estimated_cost_usd,
        });
    }
}

fn hydrate_tool_results(
    out: &mut Vec<TranscriptEntry>,
    pending_tools: &mut HashMap<String, (String, Option<Value>)>,
    results: &[ContentBlock],
) {
    for block in results {
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        else {
            continue;
        };
        let call_id = tool_use_id.to_string();
        let (tool_name, input) = pending_tools
            .remove(&call_id)
            .unwrap_or_else(|| ("tool".to_owned(), None));
        let header_summary = format_tool_header(&tool_name, input.as_ref());
        let mut full = String::new();
        let mut captured_spill: Option<String> = None;
        let mut captured_orig_bytes: Option<usize> = None;
        for out_blk in content {
            match out_blk {
                medal_protocol::ToolOutputBlock::Text { text } => {
                    if !full.is_empty() {
                        full.push('\n');
                    }
                    full.push_str(text);
                }
                medal_protocol::ToolOutputBlock::TruncatedNotice {
                    original_bytes,
                    kept_bytes,
                    spill_path,
                } => {
                    captured_orig_bytes = Some(*original_bytes);
                    if let Some(p) = spill_path {
                        captured_spill = Some(p.clone());
                    }
                    if !full.is_empty() {
                        full.push('\n');
                    }
                    let notice = match spill_path {
                        Some(path) => format!(
                            "[truncated: kept {kept_bytes} of {original_bytes} bytes; full output saved to {path}]"
                        ),
                        None => {
                            format!("[truncated: kept {kept_bytes} of {original_bytes} bytes]")
                        }
                    };
                    full.push_str(&notice);
                }
                _ => {}
            }
        }
        let preview = full.lines().next().unwrap_or("").to_owned();
        out.push(TranscriptEntry::ToolExecution {
            call_id,
            tool_name,
            header_summary,
            input,
            output_preview: preview,
            full_output: (!full.trim().is_empty()).then_some(full),
            spill_path: captured_spill,
            original_output_bytes: captured_orig_bytes,
            loaded_spill_output: None,
            is_error: *is_error,
            duration_ms: 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ToolCallId, TurnId};
    use serde_json::json;

    use super::*;

    #[test]
    fn formats_smart_tool_headers_and_hydrates_entries() {
        assert_eq!(
            format_tool_header(
                "read_file",
                Some(&json!({"path": "src/lib.rs", "start_line": 10, "end_line": 20}))
            ),
            "Read(src/lib.rs L10-20)"
        );
        assert_eq!(
            format_tool_header("edit_file", Some(&json!({"path": "Cargo.toml"}))),
            "Edit(Cargo.toml)"
        );
        assert_eq!(
            format_tool_header(
                "shell_exec",
                Some(&json!({"command": "cargo test --workspace"}))
            ),
            "Bash(cargo test --workspace)"
        );

        let tid = TurnId::new();
        let cid = ToolCallId::new("c1").unwrap();
        let e1 = SessionEntry::new(
            None,
            1,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("check main.rs")],
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            2,
            EntryPayload::AssistantMessage {
                turn_id: tid,
                content: vec![ContentBlock::ToolUse {
                    id: cid.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "src/main.rs"}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let e3 = SessionEntry::new(
            Some(e2.id),
            3,
            EntryPayload::ToolResults {
                turn_id: tid,
                results: vec![ContentBlock::tool_result_text(cid, "fn main() {}", false)],
                delegated_usage: TokenUsage::default(),
            },
        );
        let hydrated = hydrate_from_entries(&[e1, e2, e3], None);
        assert_eq!(hydrated.len(), 2);
        assert!(matches!(
            &hydrated[1],
            TranscriptEntry::ToolExecution { header_summary, .. } if header_summary == "Read(src/main.rs)"
        ));
    }

    #[test]
    fn narrow_banner_expanded_error_tool_and_truncated_notice_work() {
        let theme = ThemePalette::adaptive(true);
        let banner = BannerInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            model_id: "claude-sonnet-5-6".to_owned(),
            provider_id: "anthropic".to_owned(),
            api_key_status: "missing".to_owned(),
            provider_ready: false,
            protocol: WireProtocol::AnthropicMessages,
            thinking: ThinkingMode::Disabled,
            effort: None,
            policy_mode: PolicyMode::Standard,
            sandbox_enabled: true,
            workspace: "/tmp/very/long/workspace/path".to_owned(),
            git_branch: Some("feat/rich-tui".to_owned()),
            session_id: SessionId::new(),
            memory_count: 1,
            builtin_command_count: 29,
            custom_command_count: 2,
        };
        let rendered = render_banner(&banner, 30, &theme);
        assert_eq!(rendered.len(), 2);
        assert!(rendered[0].to_string().contains("medal"));
        assert!(rendered[1].to_string().contains('◉'));
        for line in &rendered {
            assert!(line.width() <= 30);
            assert!(!line.to_string().contains(['╭', '│', '╰']));
        }

        let failed_entry = TranscriptEntry::ToolExecution {
            call_id: "c_err".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(false)".to_owned(),
            input: Some(json!({"command": "false"})),
            output_preview: "fatal error line".to_owned(),
            full_output: Some("fatal error line\nmore details".to_owned()),
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: true,
            duration_ms: 120,
        };
        let expanded_lines = render_entry_inspector(&failed_entry, 80, &theme, true);
        let joined: String = expanded_lines
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("$ false"), "{joined}");
        let err_line = expanded_lines
            .iter()
            .find(|l| l.to_string().contains("fatal error line"))
            .expect("error output line");
        assert_eq!(err_line.spans[1].style.fg, theme.error.fg);

        let tid = TurnId::new();
        let cid = ToolCallId::new("c_trunc").unwrap();
        let e1 = SessionEntry::new(
            None,
            1,
            EntryPayload::AssistantMessage {
                turn_id: tid,
                content: vec![ContentBlock::ToolUse {
                    id: cid.clone(),
                    name: "shell_exec".to_owned(),
                    input: json!({"command": "cat huge.log"}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            2,
            EntryPayload::ToolResults {
                turn_id: tid,
                results: vec![ContentBlock::ToolResult {
                    tool_use_id: cid,
                    content: vec![
                        medal_protocol::ToolOutputBlock::text("head line"),
                        medal_protocol::ToolOutputBlock::TruncatedNotice {
                            original_bytes: 10_000,
                            kept_bytes: 512,
                            spill_path: Some("/tmp/spill.log".to_owned()),
                        },
                    ],
                    is_error: false,
                }],
                delegated_usage: TokenUsage::default(),
            },
        );
        let hydrated = hydrate_from_entries(&[e1, e2], None);
        assert_eq!(hydrated.len(), 1);
        assert!(matches!(
            &hydrated[0],
            TranscriptEntry::ToolExecution { full_output: Some(full), .. }
                if full.contains("head line")
                    && full.contains("[truncated: kept 512 of 10000 bytes; full output saved to /tmp/spill.log]")
        ));
    }

    #[test]
    fn formats_phase3_tool_headers() {
        assert_eq!(
            format_tool_header(
                "todo_write",
                Some(&json!({"items": [
                    {"id": "1", "content": "A", "status": "completed"},
                    {"id": "2", "content": "B", "status": "in_progress"}
                ]}))
            ),
            "Todo(1/2 done)"
        );
        assert_eq!(
            format_tool_header("ask_user", Some(&json!({"question": "Which DB?"}))),
            "Ask(\"Which DB?\")"
        );
        assert_eq!(
            format_tool_header("shell_bg_start", Some(&json!({"command": "npm run dev"}))),
            "BgStart(npm run dev)"
        );
        assert_eq!(
            format_tool_header("shell_bg_poll", Some(&json!({"job_id": "bg_1"}))),
            "BgPoll(bg_1)"
        );
        assert_eq!(
            format_tool_header("shell_bg_stop", Some(&json!({"job_id": "bg_1"}))),
            "BgStop(bg_1)"
        );
        assert_eq!(
            format_tool_header(
                "spawn_subagent",
                Some(&json!({"prompt": "scan crate", "model": "fast", "effort": "low"}))
            ),
            "Subagent[fast,effort=low](scan crate)"
        );
    }

    #[test]
    fn format_shell_command_lines_respects_quotes_escapes_and_operators() {
        assert_eq!(format_shell_command_lines(""), Vec::<String>::new());
        assert_eq!(
            format_shell_command_lines("echo 'a && b | c; d'"),
            vec!["echo 'a && b | c; d'"]
        );
        assert_eq!(
            format_shell_command_lines(r#"echo "foo || bar" && ls | grep rs; echo done"#),
            vec![
                r#"echo "foo || bar" &&"#,
                "  ls |",
                "  grep rs;",
                "  echo done",
            ]
        );
        assert_eq!(
            format_shell_command_lines(r"echo a\;b && foo 2>&1 || bar"),
            vec![r"echo a\;b &&", "  foo 2>&1 ||", "  bar"]
        );
        let long_pipe = (1..=15)
            .map(|i| format!("step_{i} --arg={i}"))
            .collect::<Vec<_>>()
            .join(" && ");
        let lines = format_shell_command_lines(&long_pipe);
        assert_eq!(lines.len(), 15);
        assert!(lines[0].ends_with("&&"));
        assert!(lines[1].starts_with("  step_2"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn progressive_stage0_shows_cmd_badge_and_never_stale_fs_hint_in_fullscreen() {
        let theme = ThemePalette::adaptive(false);
        let cfg = ExpandConfig::default();
        let long_cmd = "cd /repo && cargo fmt --check && cargo clippy --workspace --all-targets && cargo test --workspace --locked";
        let header = format_tool_header("shell_exec", Some(&json!({"command": long_cmd})));
        let cmd_only_entry = TranscriptEntry::ToolExecution {
            call_id: "c_cmd".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: header,
            input: Some(json!({"command": long_cmd})),
            output_preview: "ok".to_owned(),
            full_output: Some("ok".to_owned()),
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 420,
        };
        assert!(cmd_only_entry.is_command_truncated());
        assert!(!cmd_only_entry.is_output_truncated());
        assert_eq!(cmd_only_entry.raw_command_text().as_deref(), Some(long_cmd));

        // Fullscreen Stage 0 shows chevron, [+3L · Nc] badge, [Expand], [Inspect], and NEVER (/fs to expand)
        let fs_rendered = render_entry_progressive(
            &cmd_only_entry,
            120,
            &theme,
            false,
            ToolExpandLevel::Collapsed,
            true,
            &cfg,
            MarkdownRenderOptions::default(),
        );
        let fs_text: String = fs_rendered
            .lines
            .iter()
            .map(|(l, _)| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(fs_text.contains("▸ "), "{fs_text}");
        assert!(fs_text.contains("+3L · "), "{fs_text}");
        assert!(fs_text.contains("[Expand]"), "{fs_text}");
        assert!(fs_text.contains("[Inspect]"), "{fs_text}");
        assert!(!fs_text.contains("(/fs to expand)"), "{fs_text}");
        assert!(
            fs_rendered
                .hit_zones
                .iter()
                .any(|hz| hz.action == EntryClickAction::ToggleCollapse)
        );
        assert!(
            fs_rendered
                .hit_zones
                .iter()
                .any(|hz| hz.action == EntryClickAction::OpenDrawer)
        );

        // Inline Stage 0 shows subtle Ctrl+O inspect hint
        let inline_rendered = render_entry_progressive(
            &cmd_only_entry,
            120,
            &theme,
            false,
            ToolExpandLevel::Collapsed,
            false,
            &cfg,
            MarkdownRenderOptions::default(),
        );
        let inline_text: String = inline_rendered
            .lines
            .iter()
            .map(|(l, _)| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(inline_text.contains("Ctrl+O inspect"), "{inline_text}");

        // Long output entry in Fullscreen Stage 0 shows [Peek +24] [Inspect] and NEVER (/fs to expand)
        let long_out = (1..=40)
            .map(|i| format!("output line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out_entry = TranscriptEntry::ToolExecution {
            call_id: "c_out".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(cat log)".to_owned(),
            input: Some(json!({"command": "cat log"})),
            output_preview: "output line 1".to_owned(),
            full_output: Some(long_out),
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 100,
        };
        let fs_out = render_entry_progressive(
            &out_entry,
            100,
            &theme,
            false,
            ToolExpandLevel::Collapsed,
            true,
            &cfg,
            MarkdownRenderOptions::default(),
        );
        let fs_out_text: String = fs_out
            .lines
            .iter()
            .map(|(l, _)| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(fs_out_text.contains("[Peek +24]"), "{fs_out_text}");
        assert!(fs_out_text.contains("[Inspect]"), "{fs_out_text}");
        assert!(!fs_out_text.contains("(/fs to expand)"), "{fs_out_text}");

        // Inline Stage 0 truncated output shows (Ctrl+O inspect · /fs interactive)
        let inline_out = render_entry_progressive(
            &out_entry,
            100,
            &theme,
            false,
            ToolExpandLevel::Collapsed,
            false,
            &cfg,
            MarkdownRenderOptions::default(),
        );
        let inline_out_text: String = inline_out
            .lines
            .iter()
            .map(|(l, _)| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            inline_out_text.contains("(Ctrl+O inspect · /fs interactive)"),
            "{inline_out_text}"
        );
    }

    #[test]
    fn expand_config_serde_defaults_and_hydrate_thinking_and_model_changed() {
        let cfg: ExpandConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg, ExpandConfig::default());
        assert_eq!(cfg.peek_command_lines, 10);
        assert_eq!(cfg.peek_output_lines, 24);
        assert_eq!(cfg.peek_output_step, 30);
        assert_eq!(cfg.peek_output_max_lines, 120);

        let e1 = SessionEntry::new(
            None,
            1,
            EntryPayload::ThinkingChanged {
                thinking: medal_protocol::ThinkingConfig::adaptive(ReasoningEffort::High),
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            2,
            EntryPayload::ModelChanged {
                previous: "a".to_owned(),
                current: "b".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        let hydrated = hydrate_from_entries(&[e1, e2], None);
        assert_eq!(hydrated.len(), 2);
        assert!(matches!(
            &hydrated[0],
            TranscriptEntry::Notice { text, is_error: false } if text.contains("thinking effort: high")
        ));
        assert!(matches!(
            &hydrated[1],
            TranscriptEntry::Notice { text, is_error: false } if text == "model: a -> b"
        ));
    }
}
