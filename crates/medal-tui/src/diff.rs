//! Unified Diff 着色渲染与 `edit_file` 审批前词级高亮 + 双栏行号 Diff 预览生成。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use similar::{ChangeTag, TextDiff};

use crate::theme::ThemePalette;

/// 判断多行文本是否包含标准 Unified Diff 片段。
pub fn looks_like_unified_diff(text: &str) -> bool {
    let mut has_hunk = false;
    let mut has_headers = false;
    for line in text.lines().take(60) {
        if line.starts_with("@@ ") {
            has_hunk = true;
        } else if line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("diff --git")
        {
            has_headers = true;
        }
    }
    has_hunk || has_headers
}

fn expand_tabs(s: &str) -> String {
    if s.contains('\t') {
        s.replace('\t', "    ")
    } else {
        s.to_owned()
    }
}

fn parse_hunk_starts(header: &str) -> Option<(usize, usize)> {
    let rest = header.strip_prefix("@@ -")?;
    let (old_part, after_old) = rest.split_once(' ')?;
    let new_part = after_old.strip_prefix('+')?.split_whitespace().next()?;
    let old_start: usize = old_part.split(',').next()?.parse().ok()?;
    let new_start: usize = new_part.split(',').next()?.parse().ok()?;
    Some((old_start, new_start))
}

fn format_gutter(old_no: Option<usize>, new_no: Option<usize>, width: usize) -> String {
    let old_s = old_no.map_or_else(|| " ".repeat(width), |n| format!("{n:>width$}"));
    let new_s = new_no.map_or_else(|| " ".repeat(width), |n| format!("{n:>width$}"));
    format!("  {old_s} {new_s} │ ")
}

fn render_inline_diff_pair(
    old_line: &str,
    new_line: &str,
    old_no: usize,
    new_no: usize,
    gutter_w: usize,
    theme: &ThemePalette,
) -> (Line<'static>, Line<'static>) {
    let word_diff = TextDiff::from_words(old_line, new_line);
    let mut del_spans = vec![
        Span::styled(
            format_gutter(Some(old_no), None, gutter_w),
            theme.code_gutter,
        ),
        Span::styled("-", theme.diff_del),
    ];
    let mut add_spans = vec![
        Span::styled(
            format_gutter(None, Some(new_no), gutter_w),
            theme.code_gutter,
        ),
        Span::styled("+", theme.diff_add),
    ];

    for change in word_diff.iter_all_changes() {
        let piece = expand_tabs(change.value());
        match change.tag() {
            ChangeTag::Equal => {
                del_spans.push(Span::styled(piece.clone(), theme.diff_del));
                add_spans.push(Span::styled(piece, theme.diff_add));
            }
            ChangeTag::Delete => {
                del_spans.push(Span::styled(piece, theme.diff_del_inline));
            }
            ChangeTag::Insert => {
                add_spans.push(Span::styled(piece, theme.diff_add_inline));
            }
        }
    }

    (Line::from(del_spans), Line::from(add_spans))
}

fn append_paired_diff_block(
    del_lines_raw: &[&str],
    add_lines_raw: &[&str],
    old_start: usize,
    new_start: usize,
    gutter_w: usize,
    theme: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    let paired = del_lines_raw.len().min(add_lines_raw.len());
    let mut del_out = Vec::with_capacity(del_lines_raw.len());
    let mut add_out = Vec::with_capacity(add_lines_raw.len());

    for p in 0..paired {
        let (d, a) = render_inline_diff_pair(
            del_lines_raw[p],
            add_lines_raw[p],
            old_start + p,
            new_start + p,
            gutter_w,
            theme,
        );
        del_out.push(d);
        add_out.push(a);
    }
    for (offset, line) in del_lines_raw.iter().enumerate().skip(paired) {
        del_out.push(Line::from(vec![
            Span::styled(
                format_gutter(Some(old_start + offset), None, gutter_w),
                theme.code_gutter,
            ),
            Span::styled("-", theme.diff_del),
            Span::styled(expand_tabs(line), theme.diff_del),
        ]));
    }
    for (offset, line) in add_lines_raw.iter().enumerate().skip(paired) {
        add_out.push(Line::from(vec![
            Span::styled(
                format_gutter(None, Some(new_start + offset), gutter_w),
                theme.code_gutter,
            ),
            Span::styled("+", theme.diff_add),
            Span::styled(expand_tabs(line), theme.diff_add),
        ]));
    }
    out.extend(del_out);
    out.extend(add_out);
}

/// 将 Unified Diff 文本渲染为带语法着色、双栏行号与行内词级高亮的 [`Line`] 列表（支持可选最大显示行数折叠）。
pub fn render_unified_diff(
    text: &str,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let raw_lines: Vec<&str> = text.lines().collect();
    if !raw_lines.iter().any(|l| parse_hunk_starts(l).is_some()) {
        return render_plain_diff_lines(&raw_lines, max_lines, theme);
    }

    let gutter_w = estimate_max_hunk_line(&raw_lines).to_string().len().max(2);
    let mut rendered: Vec<Line<'static>> = Vec::with_capacity(raw_lines.len());
    let mut old_ln: Option<usize> = None;
    let mut new_ln: Option<usize> = None;
    let mut idx = 0usize;

    while idx < raw_lines.len() {
        let raw = raw_lines[idx];
        if raw.starts_with("+++")
            || raw.starts_with("---")
            || raw.starts_with("diff --git")
            || raw.starts_with("index ")
        {
            rendered.push(Line::from(Span::styled(
                format!("  {}", expand_tabs(raw)),
                theme.diff_header,
            )));
            idx += 1;
            continue;
        }
        if let Some((o, n)) = parse_hunk_starts(raw) {
            old_ln = Some(o);
            new_ln = Some(n);
            rendered.push(Line::from(Span::styled(
                format!("  {}", expand_tabs(raw)),
                theme.diff_hunk,
            )));
            idx += 1;
            continue;
        }

        if raw.starts_with('-')
            && let (Some(o_start), Some(n_start)) = (old_ln, new_ln)
        {
            let del_start = idx;
            while idx < raw_lines.len()
                && raw_lines[idx].starts_with('-')
                && !raw_lines[idx].starts_with("---")
            {
                idx += 1;
            }
            let del_body: Vec<&str> = raw_lines[del_start..idx].iter().map(|s| &s[1..]).collect();
            let add_start = idx;
            while idx < raw_lines.len()
                && raw_lines[idx].starts_with('+')
                && !raw_lines[idx].starts_with("+++")
            {
                idx += 1;
            }
            let add_body: Vec<&str> = raw_lines[add_start..idx].iter().map(|s| &s[1..]).collect();
            append_paired_diff_block(
                &del_body,
                &add_body,
                o_start,
                n_start,
                gutter_w,
                theme,
                &mut rendered,
            );
            old_ln = Some(o_start.saturating_add(del_body.len()));
            new_ln = Some(n_start.saturating_add(add_body.len()));
            continue;
        }

        if raw.starts_with('+')
            && let Some(n) = new_ln
        {
            rendered.push(Line::from(vec![
                Span::styled(format_gutter(None, Some(n), gutter_w), theme.code_gutter),
                Span::styled(expand_tabs(raw), theme.diff_add),
            ]));
            new_ln = Some(n.saturating_add(1));
        } else if raw.starts_with(' ')
            && let (Some(o), Some(n)) = (old_ln, new_ln)
        {
            rendered.push(Line::from(vec![
                Span::styled(format_gutter(Some(o), Some(n), gutter_w), theme.code_gutter),
                Span::styled(expand_tabs(raw), theme.diff_ctx),
            ]));
            old_ln = Some(o.saturating_add(1));
            new_ln = Some(n.saturating_add(1));
        } else {
            rendered.push(Line::from(Span::styled(
                format!("  {}", expand_tabs(raw)),
                theme.diff_ctx,
            )));
        }
        idx += 1;
    }

    truncate_diff_output(rendered, max_lines, theme)
}

fn render_plain_diff_lines(
    raw_lines: &[&str],
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let total = raw_lines.len();
    let limit = max_lines.unwrap_or(total);
    let shown = total.min(limit);

    let mut out = Vec::with_capacity(shown + 1);
    for raw in raw_lines.iter().take(shown) {
        let style = if raw.starts_with("+++")
            || raw.starts_with("---")
            || raw.starts_with("diff --git")
            || raw.starts_with("index ")
        {
            theme.diff_header
        } else if raw.starts_with("@@") {
            theme.diff_hunk
        } else if raw.starts_with('+') {
            theme.diff_add
        } else if raw.starts_with('-') {
            theme.diff_del
        } else {
            theme.diff_ctx
        };
        let expanded = expand_tabs(raw);
        out.push(Line::from(Span::styled(format!("  {expanded}"), style)));
    }

    if total > shown {
        let hidden = total.saturating_sub(shown);
        out.push(Line::from(Span::styled(
            format!("  … +{hidden} more diff line(s) (Ctrl+O to expand)"),
            theme.dim,
        )));
    }
    out
}

fn estimate_max_hunk_line(raw_lines: &[&str]) -> usize {
    let mut max_no = 1usize;
    let mut old_ln = 0usize;
    let mut new_ln = 0usize;
    for raw in raw_lines {
        if let Some((o, n)) = parse_hunk_starts(raw) {
            old_ln = o;
            new_ln = n;
        } else if raw.starts_with('-') && !raw.starts_with("---") {
            old_ln = old_ln.saturating_add(1);
        } else if raw.starts_with('+') && !raw.starts_with("+++") {
            new_ln = new_ln.saturating_add(1);
        } else if raw.starts_with(' ') {
            old_ln = old_ln.saturating_add(1);
            new_ln = new_ln.saturating_add(1);
        }
        max_no = max_no.max(old_ln).max(new_ln);
    }
    max_no
}

fn truncate_diff_output(
    mut lines: Vec<Line<'static>>,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let total = lines.len();
    let limit = max_lines.unwrap_or(total);
    if total > limit {
        lines.truncate(limit);
        let hidden = total.saturating_sub(limit);
        lines.push(Line::from(Span::styled(
            format!("  … +{hidden} more diff line(s) (Ctrl+O to expand)"),
            theme.dim,
        )));
    }
    lines
}

/// 根据 `edit_file` 审批入参生成执行前彩色 Diff 预览（含双栏旧/新行号与 `similar` 词级行内高亮）。
pub fn build_edit_preview_diff(
    path: &str,
    old_text: &str,
    new_text: &str,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let diff = TextDiff::from_lines(old_text, new_text);
    let groups = diff.grouped_ops(2);
    if groups.is_empty() {
        return Vec::new();
    }

    let max_old = old_text.lines().count().max(1);
    let max_new = new_text.lines().count().max(1);
    let gutter_w = max_old.max(max_new).to_string().len().max(2);

    let mut out = Vec::new();
    out.push(Line::from(Span::styled(
        format!("  --- {path}"),
        theme.diff_header,
    )));
    out.push(Line::from(Span::styled(
        format!("  +++ {path}"),
        theme.diff_header,
    )));

    for group in &groups {
        let Some(first) = group.first() else {
            continue;
        };
        let Some(last) = group.last() else {
            continue;
        };
        let old_start = first.old_range().start + 1;
        let old_len = last.old_range().end.saturating_sub(first.old_range().start);
        let new_start = first.new_range().start + 1;
        let new_len = last.new_range().end.saturating_sub(first.new_range().start);
        out.push(Line::from(Span::styled(
            format!("  @@ -{old_start},{old_len} +{new_start},{new_len} @@"),
            theme.diff_hunk,
        )));

        for op in group {
            match *op {
                similar::DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    let old_body: Vec<&str> = diff.old_slices()[old_index..old_index + old_len]
                        .iter()
                        .map(|s| s.trim_end_matches(['\r', '\n']))
                        .collect();
                    let new_body: Vec<&str> = diff.new_slices()[new_index..new_index + new_len]
                        .iter()
                        .map(|s| s.trim_end_matches(['\r', '\n']))
                        .collect();
                    append_paired_diff_block(
                        &old_body,
                        &new_body,
                        old_index + 1,
                        new_index + 1,
                        gutter_w,
                        theme,
                        &mut out,
                    );
                }
                _ => {
                    for change in diff.iter_changes(op) {
                        let (sign, base_style): (&str, Style) = match change.tag() {
                            ChangeTag::Delete => ("-", theme.diff_del),
                            ChangeTag::Insert => ("+", theme.diff_add),
                            ChangeTag::Equal => (" ", theme.diff_ctx),
                        };
                        let old_no = change.old_index().map(|i| i + 1);
                        let new_no = change.new_index().map(|i| i + 1);
                        let clean = change.value().trim_end_matches(['\r', '\n']);
                        out.push(Line::from(vec![
                            Span::styled(
                                format_gutter(old_no, new_no, gutter_w),
                                theme.code_gutter,
                            ),
                            Span::styled(sign, base_style),
                            Span::styled(expand_tabs(clean), base_style),
                        ]));
                    }
                }
            }
        }
    }

    truncate_diff_output(out, max_lines, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_colored_diff_and_truncates_with_hint() {
        let theme = ThemePalette::adaptive(true);
        let lines = build_edit_preview_diff(
            "src/lib.rs",
            "let a = 1;\nlet b = 2;\n",
            "let a = 1;\nlet b = 42;\nlet c = 3;\n",
            Some(4),
            &theme,
        );
        assert_eq!(lines.len(), 5);
        let joined: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("--- src/lib.rs"));
        assert!(joined.contains("Ctrl+O to expand"));

        let tabbed = render_unified_diff("+\tindented_call();", None, &theme);
        assert_eq!(
            tabbed[0].spans[0].content.as_ref(),
            "  +    indented_call();"
        );
        assert!(looks_like_unified_diff(
            "applied 1 edit(s) to 'src/lib.rs':\n--- src/lib.rs\n+++ src/lib.rs\n@@ -1,2 +1,2 @@\n-a\n+b\n"
        ));
    }

    #[test]
    fn highlights_inline_word_changes_and_dual_column_line_numbers() {
        let theme = ThemePalette::from_preset(crate::theme::ThemePreset::Truecolor, true);
        let lines = build_edit_preview_diff(
            "src/main.rs",
            "fn greet() {\n    let name = \"old_user\";\n}\n",
            "fn greet() {\n    let name = \"new_user\";\n}\n",
            None,
            &theme,
        );
        let del_line = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.as_ref() == "-"))
            .expect("delete line present");
        let add_line = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.as_ref() == "+"))
            .expect("insert line present");

        // Dual-column line numbers appear in gutter (line 2 on old side for del, new side for add)
        assert!(
            del_line.spans[0].content.contains('2') && del_line.spans[0].content.contains('│'),
            "del gutter: {:?}",
            del_line.spans[0]
        );
        assert!(
            add_line.spans[0].content.contains('2') && add_line.spans[0].content.contains('│'),
            "add gutter: {:?}",
            add_line.spans[0]
        );

        // Intra-line word-level emphasis uses distinct inline styles
        assert!(
            del_line
                .spans
                .iter()
                .any(|s| s.style == theme.diff_del_inline && s.content.contains("old_user")),
            "expected inline del emphasis: {del_line:?}"
        );
        assert!(
            add_line
                .spans
                .iter()
                .any(|s| s.style == theme.diff_add_inline && s.content.contains("new_user")),
            "expected inline add emphasis: {add_line:?}"
        );
    }
}
