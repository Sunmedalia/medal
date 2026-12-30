//! `ToolInspector` 条目元数据提取、双标签文本抽取、语法/Diff 着色、跨 Span 搜索高亮与水平切片。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use crate::diff::{looks_like_unified_diff, render_unified_diff_capped};
use crate::markdown::highlight_lines_untruncated;
use crate::popup::escape_untrusted_text;
use crate::theme::ThemePalette;
use crate::transcript::{
    MAX_INSPECTOR_JSON_BYTES, TranscriptEntry, format_bounded_pretty_json_with_limit,
    format_shell_command_lines,
};
use crate::wrap::{grapheme_display_width, truncate_line_to_width, wrap_line};

use super::InspectorTab;

pub(super) fn default_tab_for_entry(entry: &TranscriptEntry) -> InspectorTab {
    match entry {
        TranscriptEntry::ToolExecution { .. } => {
            let cmd_trunc = entry.is_command_truncated();
            let out_trunc = entry.is_output_truncated();
            let has_out = entry.output_copy_text().is_some();
            if (cmd_trunc && !out_trunc) || (!has_out && entry.raw_command_text().is_some()) {
                InspectorTab::Command
            } else {
                InspectorTab::Output
            }
        }
        _ => InspectorTab::Output,
    }
}

pub(super) fn format_inspector_title(entry: &TranscriptEntry, pos: usize, total: usize) -> String {
    match entry {
        TranscriptEntry::ToolExecution {
            tool_name,
            is_error,
            duration_ms,
            ..
        } => {
            let status = if *is_error { "error" } else { "ok" };
            let elapsed = format_duration_hundredths(*duration_ms);
            format!("Tool Inspector · {tool_name} [{pos}/{total} · {status} · {elapsed}]")
        }
        TranscriptEntry::CommandReport { title, .. } => {
            format!("Tool Inspector · {title} [{pos}/{total}]")
        }
        TranscriptEntry::Thinking {
            duration_ms,
            line_count,
            ..
        } => {
            let elapsed = format_duration_hundredths(*duration_ms);
            format!("Tool Inspector · Thinking [{pos}/{total} · {line_count}L · {elapsed}]")
        }
        _ => format!("Tool Inspector [{pos}/{total}]"),
    }
}

pub(super) fn extract_entry_meta(
    entry: &TranscriptEntry,
) -> (bool, Option<usize>, Option<String>, bool) {
    let TranscriptEntry::ToolExecution {
        input,
        spill_path,
        original_output_bytes,
        loaded_spill_output,
        ..
    } = entry
    else {
        return (false, None, None, false);
    };
    let is_spilled = spill_path.is_some() && loaded_spill_output.is_none();
    let cwd = input
        .as_ref()
        .and_then(|v| v.get("cwd"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let allow_net = input
        .as_ref()
        .and_then(|v| v.get("allow_network"))
        .and_then(Value::as_bool)
        == Some(true);
    (is_spilled, *original_output_bytes, cwd, allow_net)
}

pub(super) fn extract_tab_plain_lines(entry: &TranscriptEntry, tab: InspectorTab) -> Vec<String> {
    match (entry, tab) {
        (
            TranscriptEntry::ToolExecution {
                tool_name, input, ..
            },
            InspectorTab::Command,
        ) => {
            let Some(val) = input.as_ref() else {
                return vec!["(no command / input metadata)".to_owned()];
            };
            if matches!(tool_name.as_str(), "shell_exec" | "shell_bg_start")
                && let Some(cmd) = val.get("command").and_then(Value::as_str)
            {
                let lines = format_shell_command_lines(cmd);
                return if lines.is_empty() {
                    vec!["(empty command)".to_owned()]
                } else {
                    lines
                };
            }
            let (pretty, _) = format_bounded_pretty_json_with_limit(val, MAX_INSPECTOR_JSON_BYTES);
            if pretty.is_empty() {
                vec!["(empty input)".to_owned()]
            } else {
                pretty.lines().map(str::to_owned).collect()
            }
        }
        (TranscriptEntry::CommandReport { title, is_diff, .. }, InspectorTab::Command) => vec![
            format!("Report: {title}"),
            format!("Format: {}", if *is_diff { "unified diff" } else { "text" }),
        ],
        (
            TranscriptEntry::Thinking {
                duration_ms,
                line_count,
                ..
            },
            InspectorTab::Command,
        ) => vec![
            format!("Thinking block ({line_count} lines)"),
            format!("Duration: {}", format_duration_hundredths(*duration_ms)),
        ],
        (_, InspectorTab::Output) => {
            if let Some(out) = entry.output_copy_text() {
                let lines: Vec<String> = out.lines().map(str::to_owned).collect();
                if lines.is_empty() {
                    vec!["(empty output)".to_owned()]
                } else {
                    lines
                }
            } else {
                vec!["(no output)".to_owned()]
            }
        }
        _ => Vec::new(),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal inspector body line builder"
)]
pub(super) fn build_inspector_visual_lines(
    entry: &TranscriptEntry,
    tab: InspectorTab,
    content_w: u16,
    wrap: bool,
    h_scroll: usize,
    search_query: &str,
    active_logical_line: Option<usize>,
    theme: &ThemePalette,
) -> (Vec<Line<'static>>, Vec<usize>) {
    // Diff path for Output tab on edit_file / multi_edit / unified diff / CommandReport(is_diff)
    if tab == InspectorTab::Output {
        let diff_text = match entry {
            TranscriptEntry::ToolExecution { tool_name, .. } => {
                entry.effective_output().filter(|out| {
                    matches!(tool_name.as_str(), "edit_file" | "multi_edit")
                        || looks_like_unified_diff(out)
                })
            }
            TranscriptEntry::CommandReport {
                body,
                is_diff: true,
                ..
            } => Some(body.as_str()),
            _ => None,
        };
        if let Some(diff_src) = diff_text {
            let (raw_diff_lines, _) = render_unified_diff_capped(diff_src, None, theme);
            return finalize_styled_lines(
                raw_diff_lines,
                content_w,
                wrap,
                h_scroll,
                search_query,
                active_logical_line,
                None,
                theme,
            );
        }
    }

    let plain_lines = extract_tab_plain_lines(entry, tab);
    let safe_lines: Vec<String> = plain_lines
        .iter()
        .map(|l| escape_untrusted_text(l))
        .collect();
    let total = safe_lines.len().max(1);
    let num_w = total.to_string().len().max(2);

    let styled_body: Vec<Line<'static>> = match (entry, tab) {
        (TranscriptEntry::ToolExecution { tool_name, .. }, InspectorTab::Command) => {
            let lang = if matches!(tool_name.as_str(), "shell_exec" | "shell_bg_start") {
                "sh"
            } else {
                "json"
            };
            highlight_lines_untruncated(&safe_lines, lang, theme)
        }
        (TranscriptEntry::ToolExecution { is_error: true, .. }, InspectorTab::Output) => safe_lines
            .iter()
            .map(|l| Line::from(Span::styled(l.clone(), theme.error)))
            .collect(),
        (TranscriptEntry::Thinking { .. }, InspectorTab::Output) => safe_lines
            .iter()
            .map(|l| Line::from(Span::styled(l.clone(), theme.thinking)))
            .collect(),
        _ => safe_lines
            .iter()
            .map(|l| Line::from(Span::styled(l.clone(), theme.normal)))
            .collect(),
    };

    finalize_styled_lines(
        styled_body,
        content_w,
        wrap,
        h_scroll,
        search_query,
        active_logical_line,
        Some(num_w),
        theme,
    )
}

#[expect(clippy::too_many_arguments, reason = "internal styled line wrapper")]
fn finalize_styled_lines(
    styled_lines: Vec<Line<'static>>,
    content_w: u16,
    wrap: bool,
    h_scroll: usize,
    search_query: &str,
    active_logical_line: Option<usize>,
    line_num_width: Option<usize>,
    theme: &ThemePalette,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let query_lower = search_query.trim().to_lowercase();
    let mut out = Vec::with_capacity(styled_lines.len());
    let mut logical_to_visual = Vec::with_capacity(styled_lines.len());

    for (idx, line) in styled_lines.into_iter().enumerate() {
        logical_to_visual.push(out.len());
        let is_active_match = active_logical_line == Some(idx);
        let highlighted = if query_lower.is_empty() {
            line
        } else {
            apply_search_highlight(line, &query_lower, is_active_match, theme)
        };

        if let Some(num_w) = line_num_width {
            let gutter_style = if is_active_match {
                theme.accent
            } else {
                theme.code_gutter
            };
            let first_pfx = Span::styled(format!("{:>num_w$} │ ", idx + 1), gutter_style);
            let cont_pfx = Span::styled(format!("{} │ ", " ".repeat(num_w)), theme.code_gutter);
            if wrap {
                out.extend(wrap_line(
                    &highlighted,
                    content_w,
                    Some(first_pfx),
                    Some(&cont_pfx),
                ));
            } else {
                let shifted = slice_line_horizontal(&highlighted, h_scroll);
                let mut spans = vec![first_pfx];
                spans.extend(shifted.spans);
                out.push(truncate_line_to_width(&Line::from(spans), content_w));
            }
        } else if wrap {
            out.extend(wrap_line(&highlighted, content_w, None, None));
        } else {
            let shifted = slice_line_horizontal(&highlighted, h_scroll);
            out.push(truncate_line_to_width(&shifted, content_w));
        }
    }
    (out, logical_to_visual)
}

pub(super) fn apply_search_highlight(
    line: Line<'static>,
    needle_lower: &str,
    is_active: bool,
    theme: &ThemePalette,
) -> Line<'static> {
    if needle_lower.is_empty() || line.spans.is_empty() {
        return line;
    }
    let total_len: usize = line.spans.iter().map(|s| s.content.len()).sum();
    if total_len == 0 {
        return line;
    }

    let mut full_text = String::with_capacity(total_len);
    let mut span_ranges: Vec<(usize, usize, Style)> = Vec::with_capacity(line.spans.len());
    for span in &line.spans {
        let start = full_text.len();
        full_text.push_str(span.content.as_ref());
        let end = full_text.len();
        span_ranges.push((start, end, line.style.patch(span.style)));
    }

    let mut lower_text = String::with_capacity(full_text.len());
    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(full_text.len());
    for (orig_start, ch) in full_text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lch in ch.to_lowercase() {
            lower_text.push(lch);
            for _ in 0..lch.len_utf8() {
                byte_map.push((orig_start, orig_end));
            }
        }
    }

    let mut match_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = lower_text.get(cursor..).and_then(|s| s.find(needle_lower)) {
        let l_start = cursor + rel;
        let l_end = l_start + needle_lower.len();
        if l_end > l_start
            && let (Some(&(orig_s, _)), Some(&(_, orig_e))) =
                (byte_map.get(l_start), byte_map.get(l_end - 1))
            && orig_s < orig_e
            && full_text.is_char_boundary(orig_s)
            && full_text.is_char_boundary(orig_e)
        {
            if let Some(last) = match_ranges.last_mut()
                && orig_s <= last.1
            {
                last.1 = last.1.max(orig_e);
            } else {
                match_ranges.push((orig_s, orig_e));
            }
        }
        cursor = l_end.max(cursor + 1);
    }

    if match_ranges.is_empty() {
        return line;
    }

    let hl_style = if is_active {
        theme.match_highlight.add_modifier(Modifier::REVERSED)
    } else {
        theme.match_highlight
    };

    let mut out_spans = Vec::with_capacity(span_ranges.len() + match_ranges.len() * 2);
    for (span_start, span_end, orig_style) in span_ranges {
        let mut pos = span_start;
        for &(m_start, m_end) in &match_ranges {
            if m_end <= span_start {
                continue;
            }
            if m_start >= span_end {
                break;
            }
            let hit_start = m_start.max(pos);
            let hit_end = m_end.min(span_end);
            if hit_start > pos
                && let Some(before) = full_text.get(pos..hit_start)
            {
                out_spans.push(Span::styled(before.to_owned(), orig_style));
            }
            if hit_end > hit_start
                && let Some(hit) = full_text.get(hit_start..hit_end)
            {
                out_spans.push(Span::styled(hit.to_owned(), hl_style));
            }
            pos = hit_end;
        }
        if pos < span_end
            && let Some(rest) = full_text.get(pos..span_end)
        {
            out_spans.push(Span::styled(rest.to_owned(), orig_style));
        }
    }

    Line::from(out_spans)
}

fn slice_line_horizontal(line: &Line<'static>, skip_cols: usize) -> Line<'static> {
    if skip_cols == 0 {
        return line.clone();
    }
    let mut skipped = 0usize;
    let mut spans = Vec::new();
    for span in &line.spans {
        let mut piece = String::new();
        for g in span.content.graphemes(true) {
            let w = grapheme_display_width(g);
            if skipped < skip_cols {
                skipped = skipped.saturating_add(w);
                continue;
            }
            piece.push_str(g);
        }
        if !piece.is_empty() {
            spans.push(Span::styled(piece, span.style));
        }
    }
    Line::from(spans)
}

fn format_duration_hundredths(duration_ms: u64) -> String {
    let hundredths = duration_ms / 10;
    format!("{}.{:02}s", hundredths / 100, hundredths % 100)
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn format_bytes_human(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", (bytes as f64) / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", (bytes as f64) / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
