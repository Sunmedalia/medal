//! 结构化会话 Transcript 模型、智能工具摘要头、Scrollback/详情双模式渲染与 DAG 历史重放。

mod hydrate;
pub use hydrate::hydrate_from_entries;

use medal_core::{ContextBreakdown, ThinkingMode};
use medal_protocol::{ModelPricing, WireProtocol};
use medal_protocol::{PolicyMode, SessionId, StopReason, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diff::{looks_like_unified_diff, render_unified_diff_capped};
use crate::markdown::{MarkdownRenderOptions, render_markdown_with_meta};
use crate::popup::escape_untrusted_text;
use crate::status_bar::effort_level_and_label;
use crate::theme::ThemePalette;
use crate::wrap::{
    VisualLineMeta, compact_model_display, display_width, truncate_line_to_width,
    truncate_str_to_width, wrap_line, wrap_line_with_meta,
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

mod context;
mod model;
#[cfg(test)]
mod tests;
mod tools;

pub(crate) use context::allocate_stacked_cells;
use context::render_context_report;
pub use model::*;
pub(crate) use tools::format_bounded_pretty_json_with_limit;
use tools::render_tool_execution_progressive;
pub use tools::{format_shell_command_lines, format_tool_header};

/// 将绶带和奖章嵌入摘要原有的四行。反显箭头沿用终端背景色。
fn medal_mark(theme: &ThemePalette) -> [ratatui::text::Line<'static>; 4] {
    use ratatui::{
        style::Modifier,
        text::{Line, Span},
    };

    [
        Line::from(Span::styled(" ▀█▄ ▄█▀   ", theme.info)),
        Line::from(Span::styled("  ▄███▄    ", theme.brand)),
        Line::from(vec![
            Span::styled(" ███", theme.brand),
            Span::styled("❯", theme.brand.add_modifier(Modifier::REVERSED)),
            Span::styled("███   ", theme.brand),
        ]),
        Line::from(Span::styled("  ▀███▀    ", theme.brand)),
    ]
}

/// 启动摘要。窄终端省去边框，目录过长时优先保留项目名。
pub fn render_banner(
    info: &BannerInfo,
    width: u16,
    theme: &ThemePalette,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::text::{Line, Span};

    let framed = width >= 40;
    let inner = if framed { width.min(64) - 6 } else { width };
    let mark = (width >= 52).then(|| medal_mark(theme));
    let mark_width = mark.as_ref().map_or(0, |lines| lines[0].width());
    let text_width = usize::from(inner) - mark_width;
    let budget = if framed { text_width - 12 } else { text_width };
    let mut title = Vec::new();
    if mark.is_none() {
        title.push(Span::styled("❯ ", theme.brand));
    }
    title.push(Span::styled("medal", theme.bold));
    title.push(Span::styled(format!(" v{}", info.version), theme.dim));
    let mut rows = vec![Line::from(title)];
    let mut model = Vec::new();
    if framed {
        rows.push(Line::default());
        model.push(Span::styled("model       ", theme.dim));
    }
    if info.provider_ready {
        let (_, effort) = effort_level_and_label(info.thinking, info.effort.as_deref());
        model.push(Span::styled(
            compact_model_display(&info.model_id, budget.min(26)),
            theme.normal,
        ));
        if effort != "off"
            && model.iter().map(Span::width).sum::<usize>() + 1 + display_width(&effort)
                <= text_width
        {
            model.push(Span::styled(format!(" {effort}"), theme.dim));
        }
        if framed && model.iter().map(Span::width).sum::<usize>() + 8 <= text_width {
            model.push(Span::styled("  /model", theme.dim));
        }
    } else {
        model.push(Span::styled("/login", theme.accent));
        model.push(Span::styled(" to connect", theme.dim));
    }
    let workspace = std::path::Path::new(&info.workspace)
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or(&info.workspace);
    rows.push(Line::from(model));
    if framed {
        let path = if display_width(&info.workspace) <= budget {
            info.workspace.as_str()
        } else {
            workspace
        };
        rows.push(Line::from(vec![
            Span::styled("directory   ", theme.dim),
            Span::styled(path.to_owned(), theme.normal),
        ]));
    } else {
        rows.push(Line::from(Span::styled(workspace.to_owned(), theme.dim)));
    }
    append_banner_status_rows(&mut rows, info, framed, mark_width, theme);
    if !framed {
        return rows
            .iter()
            .map(|row| truncate_line_to_width(row, width))
            .collect();
    }
    if let Some(mark) = mark {
        for (row, mut prefix) in rows.iter_mut().zip(mark) {
            prefix.spans.append(&mut row.spans);
            *row = prefix;
        }
    }
    let content = rows
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .max(36)
        .min(usize::from(inner));
    let edge = "─".repeat(content + 4);
    let mut lines = vec![Line::from(Span::styled(format!("╭{edge}╮"), theme.rule))];
    for row in rows {
        let row = truncate_line_to_width(&row, inner);
        let padding = " ".repeat(content.saturating_sub(row.width()));
        let mut spans = vec![Span::styled("│  ", theme.rule)];
        spans.extend(row.spans);
        spans.push(Span::styled(format!("{padding}  │"), theme.rule));
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(Span::styled(format!("╰{edge}╯"), theme.rule)));
    lines.push(Line::default());
    lines
}

fn append_banner_status_rows(
    rows: &mut Vec<ratatui::text::Line<'static>>,
    info: &BannerInfo,
    framed: bool,
    mark_width: usize,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};

    if framed && info.skill_count > 0 {
        let summary = if info.skill_count == 1 {
            "1 skill".to_owned()
        } else {
            format!("{} skills", info.skill_count)
        };
        rows.push(Line::from(vec![
            Span::raw(" ".repeat(mark_width)),
            Span::styled("skills      ", theme.dim),
            Span::styled(summary, theme.normal),
            Span::styled("  /skills", theme.dim),
        ]));
    }
    if !info.sandbox_enabled {
        rows.push(Line::from(vec![
            Span::raw(" ".repeat(mark_width)),
            Span::styled("sandbox off", theme.warn),
        ]));
    }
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
            // 整行着色，不向消息正文添加占位空格。条目间的空行保持默认底色。
            if let Some(surface) = theme.composer_surface() {
                for (line, _) in &mut out {
                    line.style = surface;
                }
            }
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
            w,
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
    let cont = Span::raw("  ");
    for (idx, raw_line) in text.lines().enumerate() {
        let prefix = if idx == 0 {
            Span::styled("› ", theme.user_bar)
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
        push_hard_line(out, Line::from(Span::styled("›", theme.user_bar)));
    }
    for att in attachments {
        let label = if att.is_dir {
            format!("  ↳ @{}/", att.display_path)
        } else {
            format!(
                "  ↳ @{} ({})",
                att.display_path,
                format_attachment_bytes(att.bytes)
            )
        };
        push_hard_line(out, Line::from(Span::styled(label, theme.dim)));
    }
}

#[allow(clippy::cast_precision_loss)]
fn format_attachment_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", (bytes as f64) / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", (bytes as f64) / 1024.0)
    } else {
        format!("{bytes} B")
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
            Line::from(Span::styled(format!("  └ {msg}"), theme.dim)),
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
        format!("{marker}{title}"),
        theme.bold,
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

fn render_notice(
    out: &mut Vec<MetaLine>,
    text: &str,
    is_error: bool,
    width: u16,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};
    let (icon, style) = if is_error {
        ("✗ ", theme.error)
    } else {
        ("ℹ ", theme.info)
    };
    let cont = Span::raw("  ");
    for (idx, line) in text.lines().enumerate() {
        let first = if idx == 0 {
            Span::styled(icon, style)
        } else {
            cont.clone()
        };
        let body_style = if is_error { theme.error } else { theme.dim };
        out.extend(wrap_line_with_meta(
            &Line::from(Span::styled(line.to_owned(), body_style)),
            width,
            Some(first),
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

    push_hard_line(
        out,
        truncate_line_to_width(
            &Line::from(Span::styled(title.to_owned(), theme.warn)),
            width,
        ),
    );
    let cont = Span::raw("    ");
    for (label, text) in items {
        let line = if label.trim().is_empty() {
            Line::from(Span::styled(text.clone(), theme.dim))
        } else {
            Line::from(vec![
                Span::styled(format!("{label}: "), theme.bold),
                Span::styled(text.clone(), theme.dim),
            ])
        };
        out.extend(wrap_line_with_meta(
            &line,
            width,
            Some(Span::styled("  · ", theme.dim)),
            Some(&cont),
            false,
        ));
    }
    if !hint.is_empty() {
        out.extend(wrap_line_with_meta(
            &Line::from(Span::styled(hint.to_owned(), theme.info)),
            width,
            Some(Span::styled("  ↳ ", theme.dim)),
            Some(&cont),
            false,
        ));
    }
}

#[allow(clippy::cast_precision_loss)]
pub(crate) fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

fn stop_reason_tag(stop_reason: StopReason) -> Option<(&'static str, bool)> {
    match stop_reason {
        StopReason::MaxTokens => Some(("max tokens", true)),
        StopReason::StopSequence => Some(("stop sequence", false)),
        StopReason::Refusal => Some(("refusal", true)),
        StopReason::PauseTurn => Some(("paused", false)),
        StopReason::MaxSteps => Some(("max steps", true)),
        StopReason::Failed => Some(("failed", true)),
        StopReason::Cancelled => Some(("interrupted", false)),
        // EndTurn / ToolUse 等常规结束态不输出冗余标签
        _ => None,
    }
}

fn render_turn_summary(
    out: &mut Vec<MetaLine>,
    stop_reason: StopReason,
    usage: TokenUsage,
    duration_ms: u64,
    estimated_cost_usd: Option<f64>,
    width: u16,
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
    let mut spans = vec![Span::styled("─ ", theme.rule)];
    if let Some((tag, is_warn)) = stop_reason_tag(stop_reason) {
        spans.push(Span::styled(
            tag,
            if is_warn { theme.warn } else { theme.dim },
        ));
        spans.push(Span::styled(" · ", theme.dim));
    }
    let elapsed = if width >= 30 && stop_reason == StopReason::EndTurn {
        format!("Worked for {dur}")
    } else {
        dur
    };
    spans.push(Span::styled(elapsed, theme.dim));
    let mut line = Line::from(spans);
    let mut add_metric = |value: String| {
        if line.width() + 3 + display_width(&value) <= usize::from(width) {
            line.spans
                .push(Span::styled(format!(" · {value}"), theme.dim));
        }
    };
    if total_in > 0 || usage.output_tokens > 0 {
        add_metric(format!(
            "{} in / {} out",
            format_compact_tokens(total_in),
            format_compact_tokens(usage.output_tokens)
        ));
    }
    if usage.cache_read_tokens > 0 {
        add_metric(format!("{hit_pct}% cached"));
    }
    if let Some(usd) = estimated_cost_usd.filter(|v| v.is_finite() && *v > 0.0) {
        let cost = format!("~${usd:.4}");
        add_metric(cost.trim_end_matches('0').trim_end_matches('.').to_owned());
    }
    push_hard_line(out, truncate_line_to_width(&line, width));
}

pub(crate) fn format_duration_tenths(duration_ms: u64) -> String {
    if duration_ms >= 60_000 {
        return format!("{}m {:02}s", duration_ms / 60_000, duration_ms / 1000 % 60);
    }
    let tenths = duration_ms / 100;
    format!("{}.{}s", tenths / 10, tenths % 10)
}

fn format_duration_hundredths(duration_ms: u64) -> String {
    let hundredths = duration_ms / 10;
    format!("{}.{:02}s", hundredths / 100, hundredths % 100)
}
