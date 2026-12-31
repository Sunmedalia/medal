//! 工具入参受限预览渲染与有界 Pretty JSON 格式化器。

use super::super::{
    EntryClickAction, InlineHitZone, MAX_EXPANDED_INPUT_LINE_BYTES, MAX_PRETTY_JSON_BYTES,
    MetaLine, ThemePalette, Value, VisualLineMeta, display_width, escape_untrusted_text,
    push_pill_span, push_span_col, wrap_line,
};
use super::format_shell_command_lines;

#[expect(clippy::too_many_arguments, reason = "stage 1 bounded input renderer")]
pub(super) fn render_tool_input_peek(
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
        "load_skill" => {
            if let Some(name) = input.get("name").and_then(Value::as_str) {
                push_input_line(
                    &mut raw_lines,
                    &format!("skill: {name}"),
                    theme.tool_meta,
                    width,
                    theme,
                );
            }
        }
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
