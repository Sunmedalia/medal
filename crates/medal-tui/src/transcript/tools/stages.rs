//! 工具调用 Stage 0 折叠卡片与 Stage 1 渐进展开 Peek 渲染。

use super::super::{
    EntryClickAction, ExpandConfig, InlineHitZone, MAX_INLINE_DIFF_LINES,
    MAX_INLINE_TOOL_OUTPUT_LINES, MetaLine, ThemePalette, ToolExpandLevel, TranscriptEntry, Value,
    display_width, extend_hard_lines, format_duration_hundredths, looks_like_unified_diff,
    push_hard_line, push_pill_span, push_span_col, render_unified_diff_capped,
    truncate_str_to_width, wrap_line_with_meta,
};
use super::input_peek::render_tool_input_peek;
use super::{
    count_unified_diff_stats, format_cmd_truncation_badge, format_spill_bytes, tool_verb_label,
};

#[expect(
    clippy::too_many_arguments,
    reason = "internal 3-stage progressive tool execution renderer"
)]
#[allow(clippy::too_many_lines)]
pub(in crate::transcript) fn render_tool_execution_progressive(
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
        ("• ", theme.tool_ok)
    };
    let timing = if duration_ms > 0 {
        format!("  {}", format_duration_hundredths(duration_ms))
    } else {
        String::new()
    };
    let diff_stats = effective_output
        .filter(|full| {
            matches!(tool_name, "edit_file" | "multi_edit" | "write_file")
                || looks_like_unified_diff(full)
        })
        .and_then(count_unified_diff_stats);
    let diff_stats_w = diff_stats.map_or(0, |(a, r)| {
        let mut w = 2usize;
        if a > 0 {
            w = w.saturating_add(display_width(&format!("+{a}")));
        }
        if a > 0 && r > 0 {
            w = w.saturating_add(1);
        }
        if r > 0 {
            w = w.saturating_add(display_width(&format!("-{r}")));
        }
        w
    });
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
        diff_stats_w + display_width(&timing) + badge_w + display_width(" [Expand] [Inspect]")
    } else if !in_fullscreen && cmd_truncated {
        let chars = entry.command_summary_stats().map_or(0, |(_, c)| c);
        diff_stats_w
            + display_width(&timing)
            + display_width(&format!(" [+{chars}c · Ctrl+O inspect]"))
    } else {
        diff_stats_w + display_width(&timing)
    };
    let summary_budget = usize::from(width)
        .saturating_sub(cur_col.saturating_add(suffix_w))
        .max(12);
    let fitted_summary = truncate_str_to_width(header_summary, summary_budget);

    let fitted_header_visible = fitted_summary == header_summary;
    if let Some((verb, rest)) = fitted_summary.split_once('(') {
        push_span_col(&mut spans, &mut cur_col, verb.to_owned(), theme.accent);
        push_span_col(&mut spans, &mut cur_col, format!("({rest}"), theme.normal);
    } else {
        push_span_col(&mut spans, &mut cur_col, fitted_summary, theme.bold);
    }
    if let Some((added, removed)) = diff_stats {
        push_span_col(&mut spans, &mut cur_col, "  ".to_owned(), theme.dim);
        if added > 0 {
            push_span_col(
                &mut spans,
                &mut cur_col,
                format!("+{added}"),
                theme.diff_add,
            );
        }
        if added > 0 && removed > 0 {
            push_span_col(&mut spans, &mut cur_col, " ".to_owned(), theme.dim);
        }
        if removed > 0 {
            push_span_col(
                &mut spans,
                &mut cur_col,
                format!("-{removed}"),
                theme.diff_del,
            );
        }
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
            // 文件名已在工具标题中出现。仅在路径完全一致时省略重复的文件头。
            let mut raw = full.lines();
            let path = header_summary
                .split_once('(')
                .and_then(|(_, rest)| rest.strip_suffix(')'));
            let repeated_path = fitted_header_visible
                && path.is_some_and(|path| {
                    !path.is_empty()
                        && raw.next().and_then(|l| l.strip_prefix("--- ")) == Some(path)
                        && raw.next().and_then(|l| l.strip_prefix("+++ ")) == Some(path)
                        && raw
                            .next()
                            .is_some_and(|l| crate::diff::parse_hunk_header(l).is_some())
                });
            for line in diff_lines
                .into_iter()
                .skip(if repeated_path { 2 } else { 0 })
            {
                push_hard_line(out, line);
            }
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
        let mut lines = full.lines();
        for (idx, line) in lines
            .by_ref()
            .take(MAX_INLINE_TOOL_OUTPUT_LINES)
            .enumerate()
        {
            let pfx = if idx == 0 { "  └ " } else { "    " };
            out.extend(wrap_line_with_meta(
                &Line::from(Span::styled(line.to_owned(), err_or_dim)),
                width,
                Some(Span::styled(pfx, theme.dim)),
                Some(&cont),
                false,
            ));
        }
        let hidden = lines.count();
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
            Some(Span::styled("  └ ", theme.dim)),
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

    let unit = if hidden == 1 {
        unit.replace("(s)", "")
    } else {
        unit.replace("(s)", "s")
    };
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
            format!("    … +{hidden} {unit}{spill_tag} · Ctrl+O inspect")
        } else {
            format!("    … output truncated{spill_tag} · Ctrl+O inspect")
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
        ("• ", theme.tool_ok)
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
        theme.pill_muted,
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
                let pfx = if idx == 0 { "  └ " } else { "    " };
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
            Some(Span::styled("  └ ", theme.dim)),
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
        theme.pill_muted,
        EntryClickAction::ToggleCollapse,
        footer_line_idx,
        hit_zones,
    );
    push_hard_line(out, Line::from(f_spans));
}
