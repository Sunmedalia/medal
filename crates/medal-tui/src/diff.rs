//! Unified Diff 着色渲染与 `edit_file` 审批前彩色 Diff 预览生成。

use ratatui::text::{Line, Span};
use similar::TextDiff;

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

/// 将 Unified Diff 文本渲染为带语法着色的 [`Line`] 列表（支持可选最大显示行数折叠）。
pub fn render_unified_diff(
    text: &str,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let raw_lines: Vec<&str> = text.lines().collect();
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
        let expanded = if raw.contains('\t') {
            raw.replace('\t', "    ")
        } else {
            (*raw).to_owned()
        };
        out.push(Line::from(Span::styled(format!("  {expanded}"), style)));
    }

    if total > shown {
        let hidden = total.saturating_sub(shown);
        out.push(Line::from(Span::styled(
            format!("  … +{hidden} more diff line(s) (/fs to expand)"),
            theme.dim,
        )));
    }
    out
}

/// 根据 `edit_file` 审批入参生成执行前彩色 Unified Diff 预览。
pub fn build_edit_preview_diff(
    path: &str,
    old_text: &str,
    new_text: &str,
    max_lines: Option<usize>,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let diff = TextDiff::from_lines(old_text, new_text)
        .unified_diff()
        .context_radius(2)
        .header(path, path)
        .to_string();
    render_unified_diff(&diff, max_lines, theme)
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
}
