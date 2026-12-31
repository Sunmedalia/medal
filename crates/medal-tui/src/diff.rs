//! Unified Diff 着色渲染与 `edit_file` 审批前词级高亮 + 双栏行号 Diff 预览生成。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use similar::{ChangeTag, TextDiff};

use crate::theme::ThemePalette;

/// 超过该字节长度的修改行跳过 `similar::TextDiff::from_words`，回退至整行样式以避免 CPU `DoS`。
const MAX_WORD_DIFF_LINE_BYTES: usize = 512;

fn is_file_header_line(raw: &str) -> bool {
    raw.starts_with("--- ")
        || raw.starts_with("---\t")
        || raw.starts_with("+++ ")
        || raw.starts_with("+++\t")
        || raw.starts_with("diff --git")
        || raw.starts_with("index ")
}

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

pub(crate) fn parse_hunk_header(header: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = header.strip_prefix("@@ -")?;
    let (old_part, after_old) = rest.split_once(' ')?;
    let new_part = after_old.strip_prefix('+')?.split_whitespace().next()?;
    let (old_start, old_count) = match old_part.split_once(',') {
        Some((s, c)) => (s.parse().ok()?, c.parse().ok()?),
        None => (old_part.parse().ok()?, 1),
    };
    let (new_start, new_count) = match new_part.split_once(',') {
        Some((s, c)) => (s.parse().ok()?, c.parse().ok()?),
        None => (new_part.parse().ok()?, 1),
    };
    Some((old_start, old_count, new_start, new_count))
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
    if old_line.len() > MAX_WORD_DIFF_LINE_BYTES || new_line.len() > MAX_WORD_DIFF_LINE_BYTES {
        return (
            Line::from(vec![
                Span::styled(
                    format_gutter(Some(old_no), None, gutter_w),
                    theme.code_gutter,
                ),
                Span::styled("-", theme.diff_del),
                Span::styled(expand_tabs(old_line), theme.diff_del),
            ]),
            Line::from(vec![
                Span::styled(
                    format_gutter(None, Some(new_no), gutter_w),
                    theme.code_gutter,
                ),
                Span::styled("+", theme.diff_add),
                Span::styled(expand_tabs(new_line), theme.diff_add),
            ]),
        );
    }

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

#[expect(clippy::too_many_arguments, reason = "internal paired diff helper")]
fn append_paired_diff_block(
    del_lines_raw: &[&str],
    add_lines_raw: &[&str],
    old_start: usize,
    new_start: usize,
    gutter_w: usize,
    theme: &ThemePalette,
    budget: Option<usize>,
    out: &mut Vec<Line<'static>>,
) {
    let del_take = budget.map_or(del_lines_raw.len(), |b| del_lines_raw.len().min(b));
    let add_take = budget.map_or(add_lines_raw.len(), |b| {
        add_lines_raw.len().min(b.saturating_sub(del_take))
    });
    if del_take == 0 && add_take == 0 {
        return;
    }

    let paired = del_lines_raw.len().min(add_lines_raw.len());
    let pair_limit = paired.min(del_take.max(add_take));
    let mut del_out = Vec::with_capacity(del_take);
    let mut add_out = Vec::with_capacity(add_take);

    for p in 0..pair_limit {
        let (d, a) = render_inline_diff_pair(
            del_lines_raw[p],
            add_lines_raw[p],
            old_start + p,
            new_start + p,
            gutter_w,
            theme,
        );
        if p < del_take {
            del_out.push(d);
        }
        if p < add_take {
            add_out.push(a);
        }
    }
    for (offset, line) in del_lines_raw
        .iter()
        .enumerate()
        .take(del_take)
        .skip(pair_limit)
    {
        del_out.push(Line::from(vec![
            Span::styled(
                format_gutter(Some(old_start + offset), None, gutter_w),
                theme.code_gutter,
            ),
            Span::styled("-", theme.diff_del),
            Span::styled(expand_tabs(line), theme.diff_del),
        ]));
    }
    for (offset, line) in add_lines_raw
        .iter()
        .enumerate()
        .take(add_take)
        .skip(pair_limit)
    {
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

/// 将 Unified Diff 文本渲染为带语法着色、双栏行号与行内词级高亮的 [`Line`] 列表，
/// 返回 `(已渲染行, 剩余未渲染原始行数)`，不附带硬编码截断脚注（供渐进式展开卡片与抽屉复用）。
#[allow(clippy::too_many_lines)]
pub(crate) fn render_unified_diff_capped(
    text: &str,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> (Vec<Line<'static>>, usize) {
    let (total_lines, max_no) = diff_stats(text);
    let Some(max_no) = max_no else {
        return render_plain_diff_lines_capped(text, total_lines, max_lines, theme);
    };
    let limit = max_lines.unwrap_or(total_lines);
    let gutter_w = max_no.to_string().len().max(2);
    let mut rendered: Vec<Line<'static>> = Vec::with_capacity(limit.min(total_lines) + 1);
    let mut old_ln: Option<usize> = None;
    let mut new_ln: Option<usize> = None;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;
    let mut lines = text.lines().peekable();

    while rendered.len() < limit {
        let Some(raw) = lines.next() else { break };
        let in_hunk = old_ln.is_some() && (old_rem > 0 || new_rem > 0);

        if raw.starts_with("diff --git")
            || (!in_hunk && is_file_header_line(raw))
            || (old_rem == 0 && (raw.starts_with("--- ") || raw.starts_with("---\t")))
            || (new_rem == 0 && (raw.starts_with("+++ ") || raw.starts_with("+++\t")))
        {
            old_ln = None;
            new_ln = None;
            old_rem = 0;
            new_rem = 0;
            rendered.push(Line::from(Span::styled(
                format!("  {}", expand_tabs(raw)),
                theme.diff_header,
            )));
            continue;
        }
        if let Some((o, o_cnt, n, n_cnt)) = parse_hunk_header(raw) {
            old_ln = Some(o);
            new_ln = Some(n);
            old_rem = o_cnt;
            new_rem = n_cnt;
            rendered.push(Line::from(Span::styled(
                format!("  {}", expand_tabs(raw)),
                theme.diff_hunk,
            )));
            continue;
        }

        if raw.starts_with('-')
            && (old_rem > 0 || !is_file_header_line(raw))
            && let (Some(o_start), Some(n_start)) = (old_ln, new_ln)
        {
            // 可见删除行的配对新增行可能远在折叠区。越过整个删除段，
            // 但两侧只保留可见行或计算其词级高亮所需的前缀。
            let budget = limit - rendered.len();
            let mut del_body = vec![&raw[1..]];
            old_rem = old_rem.saturating_sub(1);
            while let Some(line) =
                lines.next_if(|l| l.starts_with('-') && (old_rem > 0 || !is_file_header_line(l)))
            {
                old_rem = old_rem.saturating_sub(1);
                if del_body.len() < budget {
                    del_body.push(&line[1..]);
                }
            }
            let mut add_body = Vec::new();
            while add_body.len() < budget
                && let Some(line) = lines
                    .next_if(|l| l.starts_with('+') && (new_rem > 0 || !is_file_header_line(l)))
            {
                new_rem = new_rem.saturating_sub(1);
                add_body.push(&line[1..]);
            }
            append_paired_diff_block(
                &del_body,
                &add_body,
                o_start,
                n_start,
                gutter_w,
                theme,
                Some(budget),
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
            new_rem = new_rem.saturating_sub(1);
        } else if (raw.starts_with(' ') || (in_hunk && raw.is_empty()))
            && let (Some(o), Some(n)) = (old_ln, new_ln)
        {
            rendered.push(Line::from(vec![
                Span::styled(format_gutter(Some(o), Some(n), gutter_w), theme.code_gutter),
                Span::styled(expand_tabs(raw), theme.diff_ctx),
            ]));
            old_ln = Some(o.saturating_add(1));
            new_ln = Some(n.saturating_add(1));
            old_rem = old_rem.saturating_sub(1);
            new_rem = new_rem.saturating_sub(1);
        } else {
            rendered.push(Line::from(Span::styled(
                format!("  {}", expand_tabs(raw)),
                theme.diff_ctx,
            )));
        }
    }

    let hidden = total_lines - rendered.len();
    (rendered, hidden)
}

/// 将 Unified Diff 文本渲染为带语法着色、双栏行号与行内词级高亮的 [`Line`] 列表（支持可选最大显示行数折叠）。
pub fn render_unified_diff(
    text: &str,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let (rendered, hidden) = render_unified_diff_capped(text, max_lines, theme);
    let total_lines = rendered.len() + hidden;
    append_truncation_footer(rendered, total_lines, max_lines, theme)
}

fn render_plain_diff_lines_capped(
    text: &str,
    total: usize,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> (Vec<Line<'static>>, usize) {
    let limit = max_lines.unwrap_or(total);
    let shown = total.min(limit);

    let mut out = Vec::with_capacity(shown);
    for raw in text.lines().take(shown) {
        let style = if is_file_header_line(raw) {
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

    (out, total.saturating_sub(shown))
}

/// 合并行数、hunk 检测和行号宽度统计，避免缓存整份输入的行切片。
fn diff_stats(text: &str) -> (usize, Option<usize>) {
    let mut total = 0;
    let mut has_hunk = false;
    let mut max_no = 1usize;
    let mut old_ln = 0usize;
    let mut new_ln = 0usize;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;
    for raw in text.lines() {
        total += 1;
        if let Some((o, o_cnt, n, n_cnt)) = parse_hunk_header(raw) {
            has_hunk = true;
            old_ln = o;
            new_ln = n;
            old_rem = o_cnt;
            new_rem = n_cnt;
        } else if raw.starts_with("diff --git") {
            old_rem = 0;
            new_rem = 0;
        } else if raw.starts_with('-') && (old_rem > 0 || !is_file_header_line(raw)) {
            old_ln = old_ln.saturating_add(1);
            old_rem = old_rem.saturating_sub(1);
        } else if raw.starts_with('+') && (new_rem > 0 || !is_file_header_line(raw)) {
            new_ln = new_ln.saturating_add(1);
            new_rem = new_rem.saturating_sub(1);
        } else if raw.starts_with(' ') {
            old_ln = old_ln.saturating_add(1);
            new_ln = new_ln.saturating_add(1);
            old_rem = old_rem.saturating_sub(1);
            new_rem = new_rem.saturating_sub(1);
        }
        max_no = max_no.max(old_ln).max(new_ln);
    }
    (total, has_hunk.then_some(max_no))
}

fn append_truncation_footer(
    mut lines: Vec<Line<'static>>,
    total_lines: usize,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let limit = max_lines.unwrap_or(total_lines);
    if total_lines > limit {
        lines.truncate(limit);
        let hidden = total_lines.saturating_sub(limit);
        lines.push(Line::from(Span::styled(
            format!("  … +{hidden} more diff line(s)"),
            theme.dim,
        )));
    }
    lines
}

/// 根据 `edit_file` 审批入参生成执行前彩色 Diff 预览（含双栏旧/新行号与 `similar` 词级行内高亮）。
#[allow(clippy::too_many_lines)]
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

    let mut total_lines = 2usize;
    for group in &groups {
        if group.is_empty() {
            continue;
        }
        total_lines = total_lines.saturating_add(1);
        for op in group {
            total_lines = total_lines.saturating_add(match *op {
                similar::DiffOp::Replace {
                    old_len, new_len, ..
                } => old_len.saturating_add(new_len),
                similar::DiffOp::Delete { old_len, .. } => old_len,
                similar::DiffOp::Insert { new_len, .. } => new_len,
                similar::DiffOp::Equal { len, .. } => len,
            });
        }
    }

    let limit = max_lines.unwrap_or(total_lines);
    let max_old = old_text.lines().count().max(1);
    let max_new = new_text.lines().count().max(1);
    let gutter_w = max_old.max(max_new).to_string().len().max(2);

    let mut out = Vec::with_capacity(limit.min(total_lines) + 1);
    if out.len() < limit {
        out.push(Line::from(Span::styled(
            format!("  --- {path}"),
            theme.diff_header,
        )));
    }
    if out.len() < limit {
        out.push(Line::from(Span::styled(
            format!("  +++ {path}"),
            theme.diff_header,
        )));
    }

    'groups: for group in &groups {
        if out.len() >= limit {
            break;
        }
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
            if out.len() >= limit {
                break 'groups;
            }
            match *op {
                similar::DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    let old_body: Vec<&str> = diff.old_slices()[old_index..old_index + old_len]
                        .iter()
                        .take(limit - out.len())
                        .map(|s| s.trim_end_matches(['\r', '\n']))
                        .collect();
                    let new_body: Vec<&str> = diff.new_slices()[new_index..new_index + new_len]
                        .iter()
                        .take(limit - out.len())
                        .map(|s| s.trim_end_matches(['\r', '\n']))
                        .collect();
                    let remaining_budget = max_lines.map(|lim| lim.saturating_sub(out.len()));
                    append_paired_diff_block(
                        &old_body,
                        &new_body,
                        old_index + 1,
                        new_index + 1,
                        gutter_w,
                        theme,
                        remaining_budget,
                        &mut out,
                    );
                }
                _ => {
                    for change in diff.iter_changes(op) {
                        if out.len() >= limit {
                            break 'groups;
                        }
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

    append_truncation_footer(out, total_lines, max_lines, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_diff_preserves_styles_and_counts_across_block_boundaries() {
        let theme = ThemePalette::adaptive(true);
        let large = format!(
            "--- a\n+++ b\n@@ -1,4096 +1,2 @@\n{}+new value\n+second\n",
            "-old value\n".repeat(4096)
        );
        for text in [
            "",
            "plain\r\n+one\r\n-two",
            "@@ -1,3 +1,4 @@\n--- a\n-old\n+++ b\n+new\n+extra\n tail\n@@ -999 +999 @@\n-a\n+b\n",
            &large,
        ] {
            let (full, hidden) = render_unified_diff_capped(text, None, &theme);
            assert_eq!(hidden, 0);
            assert_eq!(full.len(), text.lines().count());
            for limit in 0..=14 {
                let (shown, hidden) = render_unified_diff_capped(text, Some(limit), &theme);
                assert_eq!(shown, full[..limit.min(full.len())]);
                assert_eq!(shown.len() + hidden, full.len());
            }
        }
    }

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
        assert!(joined.contains("more diff line(s)"));
        assert!(!joined.contains("Ctrl+O"));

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

    #[test]
    fn hunk_body_keeps_triple_dashes_and_pluses_as_diff_lines_and_skips_long_word_diff() {
        let theme = ThemePalette::from_preset(crate::theme::ThemePreset::Truecolor, true);
        let diff = "\
--- a/doc.md
+++ b/doc.md
@@ -1,4 +1,4 @@
 keep
----
--- comment
-old
+++count
+new
+end
--- a/second.rs
+++ b/second.rs
@@ -1,1 +1,1 @@
-a
+b
";
        let lines = render_unified_diff(diff, None, &theme);
        // Header lines outside hunk keep diff_header style
        assert_eq!(lines[0].spans[0].style, theme.diff_header);
        assert_eq!(lines[1].spans[0].style, theme.diff_header);

        // Deleted `----` and `-- comment` inside hunk stay diff_del with accurate line numbers (2, 3)
        let del_dashes = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.contains("---")) && l.spans.len() > 1)
            .expect("deleted ---- line rendered with gutter");
        assert!(del_dashes.spans[0].content.contains('2'));
        assert_eq!(del_dashes.spans[1].style, theme.diff_del);

        let add_pluses = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.contains("++count")))
            .expect("added +++count line rendered with gutter");
        assert!(add_pluses.spans[0].content.contains('2'));
        assert_eq!(add_pluses.spans[1].style, theme.diff_add);

        // Second file headers after hunk completes are still classified as diff_header
        let second_hdr = lines
            .iter()
            .find(|l| {
                l.spans
                    .iter()
                    .any(|s| s.content.contains("--- a/second.rs"))
            })
            .expect("second file header");
        assert_eq!(second_hdr.spans[0].style, theme.diff_header);

        // Oversized modified lines (> 512 bytes) skip word-level diff and fall back to line style
        let long_old = "word ".repeat(140);
        let long_new = format!("{}changed", "word ".repeat(140));
        let (d_line, a_line) = render_inline_diff_pair(&long_old, &long_new, 1, 1, 2, &theme);
        assert!(
            d_line
                .spans
                .iter()
                .all(|s| s.style != theme.diff_del_inline)
        );
        assert!(
            a_line
                .spans
                .iter()
                .all(|s| s.style != theme.diff_add_inline)
        );
    }
}
