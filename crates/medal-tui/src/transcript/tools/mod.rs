//! 工具调用摘要头、Shell 命令行折行与 3 阶段渐进式工具卡片渲染。

mod input_peek;
mod stages;

use super::{TranscriptEntry, Value, truncate_str_to_width};

pub(crate) use input_peek::format_bounded_pretty_json_with_limit;
pub(super) use stages::render_tool_execution_progressive;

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

/// 快速统计 Unified Diff 输出中的新增/删除行数（按 hunk 计数器精准区分正文中的 `---`/`+++` 行与文件头），供工具卡片标题栏展示 `+N -M`。
pub(super) fn count_unified_diff_stats(text: &str) -> Option<(usize, usize)> {
    use crate::diff::{is_file_header_line, parse_hunk_header};

    let mut added = 0usize;
    let mut removed = 0usize;
    let mut in_hunk = false;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;

    for line in text.lines() {
        if line.starts_with("diff --git") {
            in_hunk = false;
            old_rem = 0;
            new_rem = 0;
            continue;
        }
        if let Some((_, o_cnt, _, n_cnt)) = parse_hunk_header(line) {
            in_hunk = true;
            old_rem = o_cnt;
            new_rem = n_cnt;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if old_rem == 0 && new_rem == 0 && is_file_header_line(line) {
            in_hunk = false;
            continue;
        }
        if line.starts_with('+') && (new_rem > 0 || !is_file_header_line(line)) {
            added = added.saturating_add(1);
            new_rem = new_rem.saturating_sub(1);
        } else if line.starts_with('-') && (old_rem > 0 || !is_file_header_line(line)) {
            removed = removed.saturating_add(1);
            old_rem = old_rem.saturating_sub(1);
        } else if line.starts_with(' ') {
            old_rem = old_rem.saturating_sub(1);
            new_rem = new_rem.saturating_sub(1);
        }
    }
    if added > 0 || removed > 0 {
        Some((added, removed))
    } else {
        None
    }
}
