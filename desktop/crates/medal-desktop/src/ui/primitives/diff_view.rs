//! Word-level `similar` unified diff parser, generator, and bare-GPUI renderer.
//!
//! Renders dual line-number gutters (`old | new`), soft emerald/coral line tints, and brighter
//! intra-line word-change highlights matching `medal-tui/src/diff.rs` safety thresholds.

use std::ops::Range;

use gpui::{
    AnyElement, ElementId, Font, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, StyledText,
    TextRun, div, font, px, relative,
};
use similar::{ChangeTag, TextDiff};

use crate::theme::MedalTheme;
use crate::ui::primitives::DiffLineKind;

/// Lines exceeding this UTF-8 byte length skip `similar::TextDiff::from_words` to prevent CPU
/// spikes on minified or generated files.
pub const MAX_WORD_DIFF_LINE_BYTES: usize = 512;

/// A single parsed line from a unified diff with dual line numbers and intra-line highlights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiffLine {
    /// Semantic classification of this line.
    pub kind: DiffLineKind,
    /// 1-based line number in the old file (set for context and removed lines inside hunks).
    pub old_line: Option<usize>,
    /// 1-based line number in the new file (set for context and added lines inside hunks).
    pub new_line: Option<usize>,
    /// Optional diff prefix marker (`'+'`, `'-'`, `' '`).
    pub sign: Option<char>,
    /// Display text with tabs expanded to 4 spaces (body without leading sign for hunk lines).
    pub text: String,
    /// Sorted, non-overlapping UTF-8 byte ranges inside `text` marking changed words.
    pub word_highlights: Vec<Range<usize>>,
}

/// Structured unified diff ready for inspection or GPUI rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiff {
    /// Visible parsed lines (capped by `max_lines` when specified).
    pub lines: Vec<ParsedDiffLine>,
    /// Number of trailing diff lines omitted due to `max_lines`.
    pub hidden_lines: usize,
    /// Minimum digit width required to align line numbers in each gutter column.
    pub gutter_width: usize,
    /// `true` if the input contained standard `@@ -a,b +c,d @@` hunk headers.
    pub has_hunks: bool,
}

/// Return `true` if `text` resembles a standard unified diff snippet.
pub fn looks_like_unified_diff(text: &str) -> bool {
    let mut lines = text.lines().take(60).peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("diff --git ") || parse_hunk_header(line).is_some() {
            return true;
        }
        if (line.starts_with("--- ") || line.starts_with("---\t"))
            && lines
                .peek()
                .is_some_and(|next| next.starts_with("+++ ") || next.starts_with("+++\t"))
        {
            return true;
        }
    }
    false
}

/// Compute a standard unified diff string between `old` and `new` for `path` using
/// `similar::TextDiff`. Returns an empty string when `old == new`.
pub fn compute_unified_diff(path: &str, old: &str, new: &str) -> String {
    let diff = TextDiff::from_lines(old, new);
    if diff.grouped_ops(3).is_empty() {
        return String::new();
    }
    let old_header = format!("a/{path}");
    let new_header = format!("b/{path}");
    let mut unified = diff.unified_diff();
    unified.context_radius(3).header(&old_header, &new_header);
    unified.to_string()
}

/// Parse a unified diff hunk header (`@@ -old_start[,old_count] +new_start[,new_count] @@ ...`).
pub fn parse_hunk_header(header: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = header.strip_prefix("@@ -")?;
    let (old_part, after_old) = rest.split_once(' ')?;
    let (new_part, _) = after_old.strip_prefix('+')?.split_once(" @@")?;
    let (old_start, old_count) = match old_part.split_once(',') {
        Some((start, count)) => (start.parse().ok()?, count.parse().ok()?),
        None => (old_part.parse().ok()?, 1),
    };
    let (new_start, new_count) = match new_part.split_once(',') {
        Some((start, count)) => (start.parse().ok()?, count.parse().ok()?),
        None => (new_part.parse().ok()?, 1),
    };
    Some((old_start, old_count, new_start, new_count))
}

fn is_file_header_line(raw: &str) -> bool {
    raw.starts_with("--- ")
        || raw.starts_with("---\t")
        || raw.starts_with("+++ ")
        || raw.starts_with("+++\t")
        || raw.starts_with("diff --git")
        || raw.starts_with("index ")
}

fn expand_tabs(raw: &str) -> String {
    if raw.contains('\t') {
        raw.replace('\t', "    ")
    } else {
        raw.to_owned()
    }
}

fn push_merged_range(ranges: &mut Vec<Range<usize>>, range: Range<usize>) {
    if range.start >= range.end {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && last.end == range.start
    {
        last.end = range.end;
        return;
    }
    ranges.push(range);
}

fn compute_word_diff_pair(
    old_line: &str,
    new_line: &str,
    old_no: usize,
    new_no: usize,
) -> (ParsedDiffLine, ParsedDiffLine) {
    if old_line.len() > MAX_WORD_DIFF_LINE_BYTES || new_line.len() > MAX_WORD_DIFF_LINE_BYTES {
        return (
            ParsedDiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(old_no),
                new_line: None,
                sign: Some('-'),
                text: expand_tabs(old_line),
                word_highlights: Vec::new(),
            },
            ParsedDiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(new_no),
                sign: Some('+'),
                text: expand_tabs(new_line),
                word_highlights: Vec::new(),
            },
        );
    }

    let word_diff = TextDiff::from_words(old_line, new_line);
    let mut del_text = String::with_capacity(old_line.len());
    let mut add_text = String::with_capacity(new_line.len());
    let mut del_ranges = Vec::new();
    let mut add_ranges = Vec::new();

    for change in word_diff.iter_all_changes() {
        let piece = expand_tabs(change.value());
        match change.tag() {
            ChangeTag::Equal => {
                del_text.push_str(&piece);
                add_text.push_str(&piece);
            }
            ChangeTag::Delete => {
                let start = del_text.len();
                del_text.push_str(&piece);
                push_merged_range(&mut del_ranges, start..del_text.len());
            }
            ChangeTag::Insert => {
                let start = add_text.len();
                add_text.push_str(&piece);
                push_merged_range(&mut add_ranges, start..add_text.len());
            }
        }
    }

    (
        ParsedDiffLine {
            kind: DiffLineKind::Removed,
            old_line: Some(old_no),
            new_line: None,
            sign: Some('-'),
            text: del_text,
            word_highlights: del_ranges,
        },
        ParsedDiffLine {
            kind: DiffLineKind::Added,
            old_line: None,
            new_line: Some(new_no),
            sign: Some('+'),
            text: add_text,
            word_highlights: add_ranges,
        },
    )
}

fn append_paired_block(
    del_lines: &[&str],
    add_lines: &[&str],
    old_start: usize,
    new_start: usize,
    budget: usize,
    out: &mut Vec<ParsedDiffLine>,
) {
    let del_take = del_lines.len().min(budget);
    let add_take = add_lines.len().min(budget.saturating_sub(del_take));
    if del_take == 0 && add_take == 0 {
        return;
    }

    let paired = del_lines.len().min(add_lines.len());
    let pair_limit = paired.min(del_take.max(add_take));
    let mut del_out = Vec::with_capacity(del_take);
    let mut add_out = Vec::with_capacity(add_take);

    for idx in 0..pair_limit {
        let (del_line, add_line) = compute_word_diff_pair(
            del_lines[idx],
            add_lines[idx],
            old_start.saturating_add(idx),
            new_start.saturating_add(idx),
        );
        if idx < del_take {
            del_out.push(del_line);
        }
        if idx < add_take {
            add_out.push(add_line);
        }
    }

    for (offset, raw) in del_lines.iter().enumerate().take(del_take).skip(pair_limit) {
        del_out.push(ParsedDiffLine {
            kind: DiffLineKind::Removed,
            old_line: Some(old_start.saturating_add(offset)),
            new_line: None,
            sign: Some('-'),
            text: expand_tabs(raw),
            word_highlights: Vec::new(),
        });
    }

    for (offset, raw) in add_lines.iter().enumerate().take(add_take).skip(pair_limit) {
        add_out.push(ParsedDiffLine {
            kind: DiffLineKind::Added,
            old_line: None,
            new_line: Some(new_start.saturating_add(offset)),
            sign: Some('+'),
            text: expand_tabs(raw),
            word_highlights: Vec::new(),
        });
    }

    out.extend(del_out);
    out.extend(add_out);
}

fn diff_stats(diff_text: &str) -> (usize, Option<usize>) {
    let mut total = 0usize;
    let mut has_hunk = false;
    let mut max_no = 1usize;
    let mut old_ln = 0usize;
    let mut new_ln = 0usize;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;

    for raw in diff_text.lines() {
        total = total.saturating_add(1);
        if let Some((old_start, old_cnt, new_start, new_cnt)) = parse_hunk_header(raw) {
            has_hunk = true;
            old_ln = old_start;
            new_ln = new_start;
            old_rem = old_cnt;
            new_rem = new_cnt;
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

fn parse_plain_diff(diff_text: &str, total: usize, max_lines: Option<usize>) -> ParsedDiff {
    let limit = max_lines.unwrap_or(total);
    let shown = total.min(limit);
    let mut lines = Vec::with_capacity(shown);

    for raw in diff_text.lines().take(shown) {
        let (kind, sign, body) = if is_file_header_line(raw) {
            (DiffLineKind::FileHeader, None, raw)
        } else if raw.starts_with("@@") {
            (DiffLineKind::HunkHeader, None, raw)
        } else if let Some(rest) = raw.strip_prefix('+') {
            (DiffLineKind::Added, Some('+'), rest)
        } else if let Some(rest) = raw.strip_prefix('-') {
            (DiffLineKind::Removed, Some('-'), rest)
        } else {
            (DiffLineKind::Context, None, raw)
        };
        lines.push(ParsedDiffLine {
            kind,
            old_line: None,
            new_line: None,
            sign,
            text: expand_tabs(body),
            word_highlights: Vec::new(),
        });
    }

    ParsedDiff {
        lines,
        hidden_lines: total.saturating_sub(shown),
        gutter_width: 2,
        has_hunks: false,
    }
}

struct HunkCursor {
    old_ln: Option<usize>,
    new_ln: Option<usize>,
    old_rem: usize,
    new_rem: usize,
}

impl HunkCursor {
    const fn new() -> Self {
        Self {
            old_ln: None,
            new_ln: None,
            old_rem: 0,
            new_rem: 0,
        }
    }

    const fn in_hunk(&self) -> bool {
        self.old_ln.is_some() && (self.old_rem > 0 || self.new_rem > 0)
    }

    const fn reset(&mut self) {
        self.old_ln = None;
        self.new_ln = None;
        self.old_rem = 0;
        self.new_rem = 0;
    }

    const fn enter_hunk(
        &mut self,
        old_start: usize,
        old_cnt: usize,
        new_start: usize,
        new_cnt: usize,
    ) {
        self.old_ln = Some(old_start);
        self.new_ln = Some(new_start);
        self.old_rem = old_cnt;
        self.new_rem = new_cnt;
    }

    fn consume_paired_block<'a>(
        &mut self,
        first_del: &'a str,
        lines: &mut std::iter::Peekable<std::str::Lines<'a>>,
        budget: usize,
        out: &mut Vec<ParsedDiffLine>,
    ) {
        let (Some(old_start), Some(new_start)) = (self.old_ln, self.new_ln) else {
            return;
        };
        let mut del_body = vec![first_del];
        let mut del_total = 1usize;
        self.old_rem = self.old_rem.saturating_sub(1);

        while let Some(next_line) = lines.next_if(|line| {
            line.starts_with('-') && (self.old_rem > 0 || !is_file_header_line(line))
        }) {
            self.old_rem = self.old_rem.saturating_sub(1);
            del_total = del_total.saturating_add(1);
            if del_body.len() < budget
                && let Some(stripped) = next_line.strip_prefix('-')
            {
                del_body.push(stripped);
            }
        }

        let mut add_body = Vec::new();
        while add_body.len() < budget
            && let Some(next_line) = lines.next_if(|line| {
                line.starts_with('+') && (self.new_rem > 0 || !is_file_header_line(line))
            })
        {
            self.new_rem = self.new_rem.saturating_sub(1);
            if let Some(stripped) = next_line.strip_prefix('+') {
                add_body.push(stripped);
            }
        }

        append_paired_block(&del_body, &add_body, old_start, new_start, budget, out);
        self.old_ln = Some(old_start.saturating_add(del_total));
        self.new_ln = Some(new_start.saturating_add(add_body.len()));
    }
}

/// Parse `diff_text` into dual-gutter, word-diff-annotated [`ParsedDiff`] lines bounded by
/// optional `max_lines`.
pub fn parse_unified_diff(diff_text: &str, max_lines: Option<usize>) -> ParsedDiff {
    let (total_lines, max_no_opt) = diff_stats(diff_text);
    let Some(max_no) = max_no_opt else {
        return parse_plain_diff(diff_text, total_lines, max_lines);
    };

    let limit = max_lines.unwrap_or(total_lines);
    let gutter_width = max_no.to_string().len().max(2);
    let mut out = Vec::with_capacity(limit.min(total_lines));
    let mut cursor = HunkCursor::new();
    let mut lines = diff_text.lines().peekable();

    while out.len() < limit {
        let Some(raw) = lines.next() else { break };
        let in_hunk = cursor.in_hunk();

        if raw.starts_with("diff --git")
            || (!in_hunk && is_file_header_line(raw))
            || (cursor.old_rem == 0 && (raw.starts_with("--- ") || raw.starts_with("---\t")))
            || (cursor.new_rem == 0 && (raw.starts_with("+++ ") || raw.starts_with("+++\t")))
        {
            cursor.reset();
            out.push(ParsedDiffLine {
                kind: DiffLineKind::FileHeader,
                old_line: None,
                new_line: None,
                sign: None,
                text: expand_tabs(raw),
                word_highlights: Vec::new(),
            });
            continue;
        }

        if let Some((o_start, o_cnt, n_start, n_cnt)) = parse_hunk_header(raw) {
            cursor.enter_hunk(o_start, o_cnt, n_start, n_cnt);
            out.push(ParsedDiffLine {
                kind: DiffLineKind::HunkHeader,
                old_line: None,
                new_line: None,
                sign: None,
                text: expand_tabs(raw),
                word_highlights: Vec::new(),
            });
            continue;
        }

        if let Some(first_del) = raw.strip_prefix('-')
            && (cursor.old_rem > 0 || !is_file_header_line(raw))
            && cursor.old_ln.is_some()
            && cursor.new_ln.is_some()
        {
            let budget = limit.saturating_sub(out.len());
            cursor.consume_paired_block(first_del, &mut lines, budget, &mut out);
            continue;
        }

        if let Some(add_body) = raw.strip_prefix('+')
            && let Some(n) = cursor.new_ln
        {
            out.push(ParsedDiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(n),
                sign: Some('+'),
                text: expand_tabs(add_body),
                word_highlights: Vec::new(),
            });
            cursor.new_ln = Some(n.saturating_add(1));
            cursor.new_rem = cursor.new_rem.saturating_sub(1);
        } else if (raw.starts_with(' ') || (in_hunk && raw.is_empty()))
            && let (Some(o), Some(n)) = (cursor.old_ln, cursor.new_ln)
        {
            let ctx_body = raw.strip_prefix(' ').unwrap_or(raw);
            out.push(ParsedDiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(o),
                new_line: Some(n),
                sign: Some(' '),
                text: expand_tabs(ctx_body),
                word_highlights: Vec::new(),
            });
            cursor.old_ln = Some(o.saturating_add(1));
            cursor.new_ln = Some(n.saturating_add(1));
            cursor.old_rem = cursor.old_rem.saturating_sub(1);
            cursor.new_rem = cursor.new_rem.saturating_sub(1);
        } else {
            out.push(ParsedDiffLine {
                kind: DiffLineKind::Context,
                old_line: None,
                new_line: None,
                sign: None,
                text: expand_tabs(raw),
                word_highlights: Vec::new(),
            });
        }
    }

    let hidden_lines = total_lines.saturating_sub(out.len());
    ParsedDiff {
        lines: out,
        hidden_lines,
        gutter_width,
        has_hunks: true,
    }
}

fn build_diff_line_runs(
    text: &str,
    word_highlights: &[Range<usize>],
    mono_font: &Font,
    fg: Hsla,
    word_bg: Option<Hsla>,
) -> Vec<TextRun> {
    if text.is_empty() {
        return Vec::new();
    }
    let Some(highlight_bg) = word_bg else {
        return vec![TextRun {
            len: text.len(),
            font: mono_font.clone(),
            color: fg,
            background_color: None,
            underline: None,
            strikethrough: None,
        }];
    };

    let mut runs = Vec::with_capacity(word_highlights.len().saturating_mul(2).max(1));
    let mut cursor = 0usize;
    let len = text.len();

    for range in word_highlights {
        let start = range.start.min(len);
        let end = range.end.min(len);
        if start < cursor
            || start >= end
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        if start > cursor {
            runs.push(TextRun {
                len: start - cursor,
                font: mono_font.clone(),
                color: fg,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
        runs.push(TextRun {
            len: end - start,
            font: mono_font.clone(),
            color: fg,
            background_color: Some(highlight_bg),
            underline: None,
            strikethrough: None,
        });
        cursor = end;
    }

    if cursor < len {
        runs.push(TextRun {
            len: len - cursor,
            font: mono_font.clone(),
            color: fg,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }

    runs
}

/// Render a unified diff with dual line-number gutters (`old | new`), soft emerald/coral line
/// tints, brighter inline word-change highlights, and an optional truncation footer.
pub fn render_unified_diff(
    id: impl Into<ElementId>,
    diff_text: &str,
    max_lines: Option<usize>,
    theme: &MedalTheme,
) -> AnyElement {
    let root_id: ElementId = id.into();
    let parsed = parse_unified_diff(diff_text, max_lines);
    let mono_font = font(MedalTheme::mono_font());
    let scroll_id = ElementId::NamedChild(Box::new(root_id.clone()), SharedString::new_static("x"));

    let mut inner_rows = div().min_w_full().flex_shrink_0().flex().flex_col();

    for line in &parsed.lines {
        inner_rows = inner_rows.child(render_diff_row(
            line,
            parsed.has_hunks,
            parsed.gutter_width,
            &mono_font,
            theme,
        ));
    }

    let rows = div()
        .id(scroll_id)
        .w_full()
        .overflow_x_scroll()
        .flex()
        .flex_row()
        .child(inner_rows);

    let mut container = div()
        .id(root_id)
        .w_full()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_code)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_mono())
        .line_height(relative(1.45))
        .child(rows);

    if parsed.hidden_lines > 0 {
        let noun = if parsed.hidden_lines == 1 {
            "line"
        } else {
            "lines"
        };
        container = container.child(
            div()
                .w_full()
                .px(MedalTheme::space_3())
                .py(px(6.0))
                .bg(theme.bg_sidebar)
                .border_t_1()
                .border_color(theme.border_subtle)
                .font_family(MedalTheme::ui_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "... {} more {noun}",
                    parsed.hidden_lines
                ))),
        );
    }

    container.into_any_element()
}

fn render_diff_row(
    line: &ParsedDiffLine,
    show_gutter: bool,
    gutter_width: usize,
    mono_font: &Font,
    theme: &MedalTheme,
) -> AnyElement {
    match line.kind {
        DiffLineKind::FileHeader => div()
            .w_full()
            .px(MedalTheme::space_3())
            .py(px(4.0))
            .bg(theme.bg_sidebar)
            .border_b_1()
            .border_color(theme.border_subtle)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text_secondary)
            .whitespace_nowrap()
            .child(SharedString::from(line.text.clone()))
            .into_any_element(),
        DiffLineKind::HunkHeader => div()
            .w_full()
            .px(MedalTheme::space_3())
            .py(px(3.0))
            .bg(theme.diff_hunk_bg)
            .text_color(theme.diff_hunk_fg)
            .whitespace_nowrap()
            .child(SharedString::from(line.text.clone()))
            .into_any_element(),
        DiffLineKind::Added | DiffLineKind::Removed | DiffLineKind::Context => {
            render_diff_content_row(line, show_gutter, gutter_width, mono_font, theme)
        }
    }
}

fn render_diff_content_row(
    line: &ParsedDiffLine,
    show_gutter: bool,
    gutter_width: usize,
    mono_font: &Font,
    theme: &MedalTheme,
) -> AnyElement {
    let (row_bg, sign_fg, text_fg, word_bg) = match line.kind {
        DiffLineKind::Added => (
            Some(theme.diff_add_bg),
            theme.diff_add_fg,
            theme.text_primary,
            Some(theme.diff_add_word_bg),
        ),
        DiffLineKind::Removed => (
            Some(theme.diff_del_bg),
            theme.diff_del_fg,
            theme.text_primary,
            Some(theme.diff_del_word_bg),
        ),
        _ => (None, theme.text_muted, theme.text_secondary, None),
    };

    let mut row = div().w_full().flex().flex_row().items_start();
    if let Some(bg) = row_bg {
        row = row.bg(bg);
    }

    if show_gutter {
        row = row
            .child(render_gutter_cell(line.old_line, gutter_width, theme))
            .child(render_gutter_cell(line.new_line, gutter_width, theme));
    }

    let sign_str = match line.sign {
        Some('+') => "+",
        Some('-') => "-",
        _ => " ",
    };
    row = row.child(
        div()
            .flex_shrink_0()
            .px(px(6.0))
            .text_color(sign_fg)
            .whitespace_nowrap()
            .child(sign_str),
    );

    let body: AnyElement = if line.text.is_empty() {
        div().child(" ").into_any_element()
    } else {
        let runs = build_diff_line_runs(
            &line.text,
            &line.word_highlights,
            mono_font,
            text_fg,
            word_bg,
        );
        StyledText::new(SharedString::from(line.text.clone()))
            .with_runs(runs)
            .into_any_element()
    };

    row.child(
        div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .pr(MedalTheme::space_3())
            .child(body),
    )
    .into_any_element()
}

fn render_gutter_cell(
    line_no: Option<usize>,
    gutter_width: usize,
    theme: &MedalTheme,
) -> gpui::Div {
    div()
        .flex_shrink_0()
        .px(px(6.0))
        .border_r_1()
        .border_color(theme.border_subtle)
        .text_color(theme.text_muted)
        .whitespace_nowrap()
        .child(SharedString::from(format_gutter_number(
            line_no,
            gutter_width,
        )))
}

fn format_gutter_number(num: Option<usize>, width: usize) -> String {
    match num {
        Some(n) => format!("{n:>width$}"),
        None => " ".repeat(width),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunk_headers_with_and_without_counts() {
        assert_eq!(
            parse_hunk_header("@@ -10,4 +12,6 @@ fn main()"),
            Some((10, 4, 12, 6))
        );
        assert_eq!(parse_hunk_header("@@ -1 +1 @@"), Some((1, 1, 1, 1)));
        assert_eq!(parse_hunk_header("not a hunk"), None);
    }

    #[test]
    fn computes_unified_diff_and_returns_empty_when_unchanged() {
        let identical = compute_unified_diff("src/lib.rs", "let a = 1;\n", "let a = 1;\n");
        assert_eq!(identical, "");

        let diff = compute_unified_diff(
            "src/lib.rs",
            "fn greet() {\n    let name = \"old_user\";\n}\n",
            "fn greet() {\n    let name = \"new_user\";\n}\n",
        );
        assert!(looks_like_unified_diff(&diff));
        assert!(diff.contains("--- a/src/lib.rs"));
        assert!(diff.contains("+++ b/src/lib.rs"));
        assert!(diff.contains("@@ "));

        let parsed = parse_unified_diff(&diff, None);
        assert!(parsed.has_hunks);
        assert_eq!(parsed.hidden_lines, 0);

        let removed = parsed
            .lines
            .iter()
            .find(|line| line.kind == DiffLineKind::Removed)
            .expect("removed line present");
        let added = parsed
            .lines
            .iter()
            .find(|line| line.kind == DiffLineKind::Added)
            .expect("added line present");

        assert_eq!(removed.old_line, Some(2));
        assert_eq!(removed.new_line, None);
        assert_eq!(added.old_line, None);
        assert_eq!(added.new_line, Some(2));

        assert_ne!(removed.word_highlights, Vec::<Range<usize>>::new());
        assert_ne!(added.word_highlights, Vec::<Range<usize>>::new());
        let del_word = &removed.text[removed.word_highlights[0].clone()];
        let add_word = &added.text[added.word_highlights[0].clone()];
        assert!(del_word.contains("old_user"));
        assert!(add_word.contains("new_user"));
    }

    #[test]
    fn preserves_triple_markers_inside_hunk_and_resets_for_next_file() {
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
        let parsed = parse_unified_diff(diff, None);
        assert_eq!(parsed.lines[0].kind, DiffLineKind::FileHeader);
        assert_eq!(parsed.lines[1].kind, DiffLineKind::FileHeader);
        assert_eq!(parsed.lines[2].kind, DiffLineKind::HunkHeader);

        let del_dashes = parsed
            .lines
            .iter()
            .find(|l| l.kind == DiffLineKind::Removed && l.text == "---")
            .expect("deleted ---- line kept inside hunk");
        assert_eq!(del_dashes.old_line, Some(2));

        let add_pluses = parsed
            .lines
            .iter()
            .find(|l| l.kind == DiffLineKind::Added && l.text == "++count")
            .expect("added +++count line kept inside hunk");
        assert_eq!(add_pluses.new_line, Some(2));

        let second_hdr = parsed
            .lines
            .iter()
            .find(|l| l.kind == DiffLineKind::FileHeader && l.text.contains("second.rs"))
            .expect("second file header recognized");
        assert_eq!(second_hdr.old_line, None);
        assert_eq!(second_hdr.new_line, None);
    }

    #[test]
    fn skips_word_diff_on_lines_over_512_bytes_and_handles_cjk_tabs() {
        let long_old = "word ".repeat(140);
        let long_new = format!("{}changed", "word ".repeat(140));
        let (del_line, add_line) = compute_word_diff_pair(&long_old, &long_new, 1, 1);
        assert_eq!(del_line.word_highlights, Vec::<Range<usize>>::new());
        assert_eq!(add_line.word_highlights, Vec::<Range<usize>>::new());

        let (cjk_del, cjk_add) = compute_word_diff_pair("\t你好 旧世界", "\t你好 新世界", 5, 5);
        assert!(cjk_del.text.starts_with("    你好"));
        assert_ne!(cjk_del.word_highlights, Vec::<Range<usize>>::new());
        assert_ne!(cjk_add.word_highlights, Vec::<Range<usize>>::new());

        let theme = MedalTheme::dark();
        let mono = font(MedalTheme::mono_font());
        for line in [&cjk_del, &cjk_add] {
            let runs = build_diff_line_runs(
                &line.text,
                &line.word_highlights,
                &mono,
                theme.text_primary,
                Some(theme.diff_add_word_bg),
            );
            let mut cursor = 0usize;
            for run in &runs {
                cursor += run.len;
                assert!(line.text.is_char_boundary(cursor));
            }
            assert_eq!(cursor, line.text.len());
            let _styled = StyledText::new(SharedString::from(line.text.clone())).with_runs(runs);
        }
    }

    #[test]
    fn truncates_accurately_across_hunks_and_plain_diffs() {
        let diff = "\
--- a/a.rs
+++ b/a.rs
@@ -1,4 +1,4 @@
 ctx1
-old1
-old2
+new1
+new2
 ctx2
";
        let full = parse_unified_diff(diff, None);
        assert_eq!(full.hidden_lines, 0);
        assert_eq!(full.lines.len(), diff.lines().count());

        for limit in 0..=full.lines.len() {
            let capped = parse_unified_diff(diff, Some(limit));
            assert_eq!(capped.lines.len(), limit);
            assert_eq!(capped.lines.len() + capped.hidden_lines, full.lines.len());
        }

        let plain = "+added\n-removed\nplain";
        let capped_plain = parse_unified_diff(plain, Some(2));
        assert!(!capped_plain.has_hunks);
        assert_eq!(capped_plain.lines.len(), 2);
        assert_eq!(capped_plain.hidden_lines, 1);
    }

    #[test]
    fn renders_unified_diff_element_in_dark_and_light_themes() {
        let dark = MedalTheme::dark();
        let light = MedalTheme::light();
        let diff = compute_unified_diff(
            "demo.rs",
            "let a = 1;\nlet b = 2;\n",
            "let a = 1;\nlet b = 9;\nlet c = 3;\n",
        );

        let _el_full = render_unified_diff("diff-full", &diff, None, &dark);
        let _el_capped = render_unified_diff("diff-capped", &diff, Some(3), &light);
        let _el_empty = render_unified_diff("diff-empty", "", None, &dark);
    }
}
