use super::{
    EntryClickAction, ExpandConfig, InlineHitZone, MAX_EXPANDED_INPUT_LINE_BYTES,
    MAX_INLINE_DIFF_LINES, MAX_INLINE_TOOL_OUTPUT_LINES, MAX_PRETTY_JSON_BYTES, MetaLine,
    ThemePalette, ToolExpandLevel, TranscriptEntry, Value, VisualLineMeta, display_width,
    escape_untrusted_text, extend_hard_lines, format_duration_hundredths, looks_like_unified_diff,
    push_hard_line, push_pill_span, push_span_col, render_unified_diff_capped,
    truncate_str_to_width, wrap_line, wrap_line_with_meta,
};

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
pub(super) fn render_tool_execution_progressive(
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
