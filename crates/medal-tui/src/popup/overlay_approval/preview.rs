//! 工具审批预览行生成（Diff/Shell/Subagent/MultiEdit/Write/JSON）与终端控制字符转义。

use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::diff::build_edit_preview_diff;
use crate::theme::ThemePalette;
use crate::wrap::wrap_line;

use super::PendingApproval;

const MAX_APPROVAL_JSON_PREVIEW_BYTES: usize = 16 * 1024;
pub(in crate::popup) const MAX_APPROVAL_JSON_PREVIEW_LINES: usize = 200;

fn is_untrusted_terminal_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

pub(crate) fn escape_untrusted_text(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    for ch in line.chars() {
        if is_untrusted_terminal_char(ch) {
            text.extend(ch.escape_debug());
        } else {
            text.push(ch);
        }
    }
    text
}

pub(in crate::popup) fn build_approval_preview_lines(
    req: &PendingApproval,
    width: u16,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let cols = width.saturating_sub(4).max(1);
    if req.tool_name == "edit_file"
        && let (Some(path), Some(old), Some(new)) = (
            req.input.get("path").and_then(Value::as_str),
            req.input.get("old_text").and_then(Value::as_str),
            req.input.get("new_text").and_then(Value::as_str),
        )
    {
        let mut out = Vec::new();
        append_edit(&mut out, path, old, new, cols, theme);
        return out;
    }

    if req.tool_name == "multi_edit"
        && let Some(preview) = build_multi_edit_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    if req.tool_name == "write_file"
        && let Some(preview) = build_write_file_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    if matches!(req.tool_name.as_str(), "shell_exec" | "shell_bg_start")
        && let Some(preview) = build_shell_preview_lines(req, cols, theme)
    {
        return preview;
    }

    if req.tool_name == "spawn_subagent"
        && let Some(preview) = build_subagent_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    let (pretty, truncated_bytes) =
        format_bounded_json_preview(&req.input, MAX_APPROVAL_JSON_PREVIEW_BYTES);
    let mut out = Vec::new();
    let mut hit_line_cap = false;
    for line in pretty.lines() {
        let safe = escape_untrusted_text(line);
        let wrapped = wrap_line(
            &Line::from(Span::styled(format!("  {safe}"), theme.normal)),
            cols,
            None,
            None,
        );
        if out.len().saturating_add(wrapped.len()) > MAX_APPROVAL_JSON_PREVIEW_LINES {
            let room = MAX_APPROVAL_JSON_PREVIEW_LINES.saturating_sub(out.len());
            out.extend(wrapped.into_iter().take(room));
            hit_line_cap = true;
            break;
        }
        out.extend(wrapped);
    }
    if truncated_bytes || hit_line_cap {
        let note = if truncated_bytes {
            "  … (JSON preview truncated at 16 KiB)"
        } else {
            "  … (JSON preview truncated at 200 lines)"
        };
        out.push(Line::from(Span::styled(note, theme.dim)));
    }
    out
}

struct BoundedPreviewWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl std::io::Write for BoundedPreviewWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len() >= self.limit {
            self.truncated = true;
            return Err(std::io::Error::other("preview byte cap reached"));
        }
        let room = self.limit.saturating_sub(self.buf.len());
        if data.len() <= room {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        } else {
            self.buf.extend_from_slice(&data[..room]);
            self.truncated = true;
            Err(std::io::Error::other("preview byte cap reached"))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn format_bounded_json_preview(value: &Value, max_bytes: usize) -> (String, bool) {
    let mut writer = BoundedPreviewWriter {
        buf: Vec::with_capacity(max_bytes.min(4096)),
        limit: max_bytes,
        truncated: false,
    };
    let _ = serde_json::to_writer_pretty(&mut writer, value);
    let mut valid_len = writer.buf.len();
    while valid_len > 0 && std::str::from_utf8(&writer.buf[..valid_len]).is_err() {
        valid_len -= 1;
    }
    writer.buf.truncate(valid_len);
    let text = String::from_utf8(writer.buf).unwrap_or_default();
    (text, writer.truncated)
}

#[allow(clippy::too_many_lines)]
fn build_shell_preview_lines(
    req: &PendingApproval,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let cmd = req.input.get("command").and_then(Value::as_str)?;
    let bypass = req
        .input
        .get("bypass_sandbox")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bg_tag = if req.tool_name == "shell_bg_start" {
        " (background)"
    } else {
        ""
    };
    let mut out = Vec::new();
    if bypass {
        out.extend(wrap_line(
            &Line::styled(
                format!("⚠ OUTSIDE SANDBOX (OS sandbox bypassed for this command){bg_tag}"),
                theme.error,
            ),
            cols,
            None,
            None,
        ));
    }
    if req.reason.starts_with("[SANDBOX RETRY]") {
        let safe_reason =
            escape_untrusted_text(req.reason.trim_start_matches("[SANDBOX RETRY]").trim());
        out.extend(wrap_line(
            &Line::styled(format!("↻ Sandbox retry: {safe_reason}"), theme.warn),
            cols,
            None,
            None,
        ));
    }
    if !bypass
        && req.input.get("allow_network").and_then(Value::as_bool) == Some(true)
        && (medal_core::has_sandbox_overrides(&req.input)
            || req.reason.starts_with("[SANDBOX RETRY]"))
    {
        out.extend(wrap_line(
            &Line::styled(
                "Network outbound access requested (allow_network=true)",
                theme.warn,
            ),
            cols,
            None,
            None,
        ));
    }
    if req.input.get("allow_git_write").and_then(Value::as_bool) == Some(true) {
        out.extend(wrap_line(
            &Line::styled("Scope   .git write (hooks/config locked)", theme.warn),
            cols,
            None,
            None,
        ));
    }
    for (key, label) in [
        ("extra_writable_paths", "Write  "),
        ("allow_read_paths", "Read   "),
        ("allow_unix_sockets", "Socket "),
    ] {
        if let Some(arr) = req.input.get(key).and_then(Value::as_array) {
            let items: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(escape_untrusted_text)
                .collect();
            if !items.is_empty() {
                out.extend(wrap_line(
                    &Line::styled(format!("{label} {}", items.join(", ")), theme.warn),
                    cols,
                    None,
                    None,
                ));
            }
        }
    }
    if let Some(justification) = req
        .input
        .get("justification")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let safe_why = escape_untrusted_text(justification);
        out.extend(wrap_line(
            &Line::styled(format!("Reason  {safe_why}"), theme.warn),
            cols,
            None,
            None,
        ));
    }
    if let Some(cwd) = req.input.get("cwd").and_then(Value::as_str) {
        let safe_cwd = escape_untrusted_text(&format!("{cwd:?}"));
        out.extend(wrap_line(
            &Line::styled(format!("Folder  {safe_cwd}"), theme.dim),
            cols,
            None,
            None,
        ));
    }
    for (idx, line) in cmd.split('\n').enumerate() {
        let prefix = if idx == 0 { "$ " } else { "| " };
        out.extend(wrap_line(
            &Line::from(Span::styled(escape_untrusted_text(line), theme.normal)),
            cols,
            Some(Span::styled(prefix, theme.dim)),
            Some(&Span::raw("  ")),
        ));
    }
    Some(out)
}

fn build_subagent_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let prompt = input.get("prompt").and_then(Value::as_str)?;
    let read_only = input
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let model = input
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("inherit");
    let effort = input
        .get("effort")
        .and_then(Value::as_str)
        .unwrap_or("inherit");
    let mode_label = if read_only {
        "read-only (parallel)"
    } else {
        "standard (serial)"
    };
    let safe_model = escape_untrusted_text(model);
    let safe_effort = escape_untrusted_text(effort);
    let mut out = wrap_line(
        &Line::styled(
            format!("mode: {mode_label} · model: {safe_model} · effort: {safe_effort}"),
            theme.info,
        ),
        cols,
        None,
        None,
    );
    for line in prompt.lines().take(20) {
        out.extend(wrap_line(
            &Line::styled(escape_untrusted_text(line), theme.normal),
            cols,
            None,
            None,
        ));
    }
    if prompt.lines().nth(20).is_some() {
        out.extend(wrap_line(
            &Line::styled("… prompt truncated at 20 lines", theme.warn),
            cols,
            None,
            None,
        ));
    }
    Some(out)
}

// 编辑预览的旧、新路径相同，只在变更上方显示一次完整路径。
fn append_edit(
    out: &mut Vec<Line<'static>>,
    path: &str,
    old: &str,
    new: &str,
    cols: u16,
    theme: &ThemePalette,
) {
    out.extend(wrap_line(
        &Line::from(Span::styled(escape_untrusted_text(path), theme.bold)),
        cols,
        None,
        None,
    ));
    let diff = build_edit_preview_diff(path, old, new, None, theme);
    if diff.is_empty() {
        out.extend(wrap_line(
            &Line::styled("No changes", theme.dim),
            cols,
            None,
            None,
        ));
    }
    for mut line in diff.into_iter().skip(2) {
        for span in &mut line.spans {
            if span.content.chars().any(is_untrusted_terminal_char) {
                span.content = escape_untrusted_text(span.content.as_ref()).into();
            }
        }
        out.extend(wrap_line(&line, cols, None, None));
    }
}

fn build_multi_edit_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let path = input.get("path").and_then(Value::as_str)?;
    let edits = input.get("edits").and_then(Value::as_array)?;
    let mut out = Vec::new();
    for (idx, edit) in edits.iter().enumerate() {
        let (Some(old), Some(new)) = (
            edit.get("old_text").and_then(Value::as_str),
            edit.get("new_text").and_then(Value::as_str),
        ) else {
            continue;
        };
        let label = format!("{path} [edit #{}/{}]", idx + 1, edits.len());
        append_edit(&mut out, &label, old, new, cols, theme);
    }
    (!out.is_empty()).then_some(out)
}

fn build_write_file_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let path = input.get("path").and_then(Value::as_str)?;
    let content = input.get("content").and_then(Value::as_str)?;
    let total_lines = content.lines().count();
    let mut out = wrap_line(
        &Line::styled(
            format!(
                "+++ {} ({} bytes, {} lines)",
                escape_untrusted_text(path),
                content.len(),
                total_lines
            ),
            theme.diff_header,
        ),
        cols,
        None,
        None,
    );
    for (idx, raw) in content.lines().take(80).enumerate() {
        let safe = escape_untrusted_text(raw);
        let line = Line::styled(format!("  {:>3} │ +{safe}", idx + 1), theme.diff_add);
        out.extend(wrap_line(&line, cols, None, None));
    }
    if total_lines > 80 {
        out.push(Line::styled(
            format!("  … +{} more line(s)", total_lines - 80),
            theme.dim,
        ));
    }
    Some(out)
}
