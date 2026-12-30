//! 结构化会话 Transcript 模型、智能工具摘要头、Scrollback/详情双模式渲染与 DAG 历史重放。

use std::collections::HashMap;
use std::fmt::Write as _;

use medal_core::{ContextBreakdown, ThinkingMode};
use medal_protocol::{
    ContentBlock, EntryPayload, PolicyMode, SessionEntry, SessionId, StopReason, TokenUsage,
};
use medal_provider::{ModelPricing, WireProtocol};
use serde_json::Value;

use crate::diff::{looks_like_unified_diff, render_unified_diff};
use crate::markdown::{MarkdownRenderOptions, render_markdown_with_meta};
use crate::popup::escape_untrusted_text;
use crate::theme::ThemePalette;
use crate::wrap::{VisualLineMeta, truncate_str_to_width, wrap_line, wrap_line_with_meta};

type MetaLine = (ratatui::text::Line<'static>, VisualLineMeta);

fn push_hard_line(out: &mut Vec<MetaLine>, line: ratatui::text::Line<'static>) {
    out.push((line, VisualLineMeta::default()));
}

fn extend_hard_lines(out: &mut Vec<MetaLine>, lines: Vec<ratatui::text::Line<'static>>) {
    out.extend(lines.into_iter().map(|l| (l, VisualLineMeta::default())));
}

const MAX_INLINE_DIFF_LINES: usize = 24;
const MAX_INLINE_TOOL_OUTPUT_LINES: usize = 6;
const MAX_EXPANDED_INPUT_LINES: usize = 120;
const MAX_EXPANDED_INPUT_LINE_BYTES: usize = 2048;
const MAX_PRETTY_JSON_BYTES: usize = 24 * 1024;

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
    /// 判断该条目是否具备“折叠/展开”切换意义（用于全屏点击展开）。
    pub fn is_expandable(&self) -> bool {
        matches!(
            self,
            Self::Thinking { .. } | Self::ToolExecution { .. } | Self::CommandReport { .. }
        )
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

    /// 清空全部条目。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.revision = self.revision.wrapping_add(1);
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
            let single = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("Bash({})", truncate_str_to_width(&single, 56))
        }
        "shell_bg_start" => {
            let cmd = str_field("command").unwrap_or("?");
            let single = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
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
            let single = q.split_whitespace().collect::<Vec<_>>().join(" ");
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
    let single = task.split_whitespace().collect::<Vec<_>>().join(" ");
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
    render_entry_with_mode_meta(entry, width, theme, show_thinking, false, false, md_opts)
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
    render_entry_with_mode_meta(entry, width, theme, expanded, expanded, true, md_opts)
}

fn render_entry_with_mode_meta(
    entry: &TranscriptEntry,
    width: u16,
    theme: &ThemePalette,
    show_thinking: bool,
    expand_details: bool,
    inspector_mode: bool,
    md_opts: MarkdownRenderOptions,
) -> Vec<MetaLine> {
    use ratatui::text::Line;

    let w = width.max(12);
    let mut out: Vec<MetaLine> = Vec::new();
    match entry {
        TranscriptEntry::Banner(info) => {
            extend_hard_lines(&mut out, render_banner(info, w, theme));
            return out;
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
        TranscriptEntry::ToolExecution {
            tool_name,
            header_summary,
            input,
            output_preview,
            full_output,
            is_error,
            duration_ms,
            ..
        } => render_tool_execution(
            &mut out,
            tool_name,
            header_summary,
            input.as_ref(),
            output_preview,
            full_output.as_deref(),
            *is_error,
            *duration_ms,
            w,
            theme,
            expand_details,
            inspector_mode,
        ),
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
            title,
            body,
            *is_diff,
            w,
            theme,
            expand_details,
            inspector_mode,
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
    out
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

#[expect(clippy::too_many_arguments, reason = "internal entry render helper")]
fn render_tool_execution(
    out: &mut Vec<MetaLine>,
    tool_name: &str,
    header_summary: &str,
    input: Option<&Value>,
    output_preview: &str,
    full_output: Option<&str>,
    is_error: bool,
    duration_ms: u64,
    width: u16,
    theme: &ThemePalette,
    expand_details: bool,
    inspector_mode: bool,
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
    let mut header_spans = Vec::new();
    if inspector_mode {
        header_spans.push(Span::styled(
            if expand_details { "▾ " } else { "▸ " },
            theme.dim,
        ));
    }
    header_spans.push(Span::styled(dot, dot_style));
    if let Some((verb, rest)) = header_summary.split_once('(') {
        header_spans.push(Span::styled(verb.to_owned(), theme.accent));
        header_spans.push(Span::styled(format!("({rest}"), theme.bold));
    } else {
        header_spans.push(Span::styled(header_summary.to_owned(), theme.bold));
    }
    header_spans.push(Span::styled(timing, theme.tool_meta));
    push_hard_line(out, Line::from(header_spans));

    if expand_details && let Some(val) = input {
        let mut input_lines = Vec::new();
        render_tool_input_details(
            &mut input_lines,
            tool_name,
            val,
            full_output.is_some(),
            width,
            theme,
        );
        for line in input_lines {
            let gutter_w = line
                .spans
                .first()
                .filter(|s| s.content.as_ref() == "  │ ")
                .map_or(0, |s| crate::wrap::display_width(s.content.as_ref()));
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

    let cont = Span::styled("    ", theme.dim);
    let err_or_dim = if is_error { theme.error } else { theme.dim };

    if let Some(full) = full_output {
        if matches!(tool_name, "edit_file" | "multi_edit") || looks_like_unified_diff(full) {
            let limit = (!expand_details).then_some(MAX_INLINE_DIFF_LINES);
            extend_hard_lines(out, render_unified_diff(full, limit, theme));
            return;
        }
        let lines: Vec<&str> = full.lines().collect();
        let limit = if expand_details {
            lines.len()
        } else {
            MAX_INLINE_TOOL_OUTPUT_LINES
        };
        let shown = lines.len().min(limit);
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
        if lines.len() > shown {
            push_hard_line(
                out,
                Line::from(Span::styled(
                    format!(
                        "    … +{} more line(s) (/fs to expand)",
                        lines.len() - shown
                    ),
                    theme.dim,
                )),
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

/// 在展开态下将工具的完整结构化入参渲染为可读区块（供全屏点击展开复用，带 `BiDi` 转义与行数上限保护）。
pub(crate) fn render_tool_input_details(
    out: &mut Vec<ratatui::text::Line<'static>>,
    tool_name: &str,
    input: &Value,
    has_output: bool,
    width: u16,
    theme: &ThemePalette,
) {
    match tool_name {
        "shell_exec" | "shell_bg_start" => render_shell_input_details(out, input, width, theme),
        "spawn_subagent" => render_subagent_input_details(out, input, width, theme),
        "edit_file" | "multi_edit" => {
            render_edit_input_details(out, input, has_output, width, theme);
        }
        "write_file" => render_write_input_details(out, input, has_output, width, theme),
        _ => {
            if input.as_object().is_none_or(|m| !m.is_empty()) {
                let (pretty, json_truncated) = format_bounded_pretty_json(input);
                push_capped_input_lines(out, &pretty, 60, "JSON", theme.tool_meta, width, theme);
                if json_truncated {
                    push_input_line(
                        out,
                        "… (large JSON input truncated)",
                        theme.dim,
                        width,
                        theme,
                    );
                }
            }
        }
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

fn format_bounded_pretty_json(input: &Value) -> (String, bool) {
    let mut writer = BoundedJsonWriter {
        buf: Vec::with_capacity(1024),
        limit: MAX_PRETTY_JSON_BYTES,
        truncated: false,
    };
    let _ = serde_json::to_writer_pretty(&mut writer, input);
    let truncated = writer.truncated;
    let text = String::from_utf8_lossy(&writer.buf).into_owned();
    (text, truncated)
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
        let mut end = MAX_EXPANDED_INPUT_LINE_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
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

fn push_capped_input_lines(
    out: &mut Vec<ratatui::text::Line<'static>>,
    text: &str,
    max_lines: usize,
    kind_label: &str,
    style: ratatui::style::Style,
    width: u16,
    theme: &ThemePalette,
) {
    let mut shown = 0usize;
    let mut extra = 0usize;
    for line in text.lines() {
        if shown < max_lines {
            push_input_line(out, line, style, width, theme);
            shown += 1;
        } else {
            extra += 1;
        }
    }
    if extra > 0 {
        push_input_line(
            out,
            &format!("… +{extra} more {kind_label} line(s)"),
            theme.dim,
            width,
            theme,
        );
    }
}

fn render_shell_input_details(
    out: &mut Vec<ratatui::text::Line<'static>>,
    input: &Value,
    width: u16,
    theme: &ThemePalette,
) {
    let Some(cmd) = input.get("command").and_then(Value::as_str) else {
        return;
    };
    if let Some(cwd) = input.get("cwd").and_then(Value::as_str) {
        push_input_line(out, &format!("cwd: {cwd}"), theme.dim, width, theme);
    }
    if input.get("allow_network").and_then(Value::as_bool) == Some(true) {
        push_input_line(out, "allow_network: true", theme.warn, width, theme);
    }
    let lines: Vec<&str> = cmd.lines().collect();
    for (idx, line) in lines.iter().take(MAX_EXPANDED_INPUT_LINES).enumerate() {
        let pfx = if idx == 0 { "$ " } else { "| " };
        push_input_line(
            out,
            &format!("{pfx}{line}"),
            theme.shell_accent,
            width,
            theme,
        );
    }
    if lines.len() > MAX_EXPANDED_INPUT_LINES {
        push_input_line(
            out,
            &format!(
                "… +{} more command line(s)",
                lines.len() - MAX_EXPANDED_INPUT_LINES
            ),
            theme.dim,
            width,
            theme,
        );
    }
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
        push_capped_input_lines(
            out,
            prompt,
            MAX_EXPANDED_INPUT_LINES,
            "prompt",
            theme.normal,
            width,
            theme,
        );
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
        let lines: Vec<&str> = content.lines().collect();
        for (idx, line) in lines.iter().take(80).enumerate() {
            push_input_line(
                out,
                &format!("{:>4} | {line}", idx + 1),
                theme.diff_add,
                width,
                theme,
            );
        }
        if lines.len() > 80 {
            push_input_line(
                out,
                &format!("… +{} more content line(s)", lines.len() - 80),
                theme.dim,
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
fn render_command_report(
    out: &mut Vec<MetaLine>,
    title: &str,
    body: &str,
    is_diff: bool,
    width: u16,
    theme: &ThemePalette,
    expand_details: bool,
    inspector_mode: bool,
) {
    use ratatui::text::{Line, Span};
    let marker = if inspector_mode {
        if expand_details { "▾ " } else { "▸ " }
    } else {
        ""
    };
    push_hard_line(
        out,
        Line::from(Span::styled(format!("{marker}── {title} ──"), theme.info)),
    );
    if is_diff {
        let limit = (!expand_details).then_some(120);
        extend_hard_lines(out, render_unified_diff(body, limit, theme));
        return;
    }
    let lines: Vec<&str> = body.lines().collect();
    let limit = if expand_details { lines.len() } else { 80 };
    let pad = Span::raw("  ");
    for line in lines.iter().take(limit) {
        out.extend(wrap_line_with_meta(
            &Line::from(Span::styled((*line).to_owned(), theme.normal)),
            width,
            Some(pad.clone()),
            Some(&pad),
            false,
        ));
    }
    if lines.len() > limit {
        push_hard_line(
            out,
            Line::from(Span::styled(
                format!("  … +{} more line(s) (/fs to expand)", lines.len() - limit),
                theme.dim,
            )),
        );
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
            EntryPayload::ModelChanged { previous, current } => {
                out.push(TranscriptEntry::Notice {
                    text: format!("model: {previous} -> {current}"),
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
}
