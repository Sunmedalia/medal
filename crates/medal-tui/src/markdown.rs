//! 流式块级 Markdown 渲染器（基于 `pulldown-cmark`）与轻量多语言代码块高亮。

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_str_to_width, wrap_line};

const STREAM_CODE_FENCE_CHUNK_LINES: usize = 12;

#[derive(Debug, Clone)]
struct StreamingFence {
    fence_char: char,
    fence_len: usize,
    lang: String,
}

/// 流式 Markdown 增量收集器：在安全块边界将已完成行刷入原生 Scrollback，尾行保留在底部视口。
#[derive(Debug, Default)]
pub struct MarkdownStreamCollector {
    buffer: String,
    committed_bytes: usize,
    open_fence: Option<StreamingFence>,
    has_emitted_block: bool,
}

impl MarkdownStreamCollector {
    /// 创建空的流式 Markdown 收集器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 重置收集器状态。
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.committed_bytes = 0;
        self.open_fence = None;
        self.has_emitted_block = false;
    }

    /// 返回目前已收集的完整 Markdown 原文。
    pub fn full_markdown(&self) -> &str {
        &self.buffer
    }

    /// 追加新的流式文本增量。
    pub fn push_delta(&mut self, delta: &str) {
        self.buffer.push_str(delta);
    }

    /// 提取自上次提交以来已稳定定型的渲染行，准备刷入终端原生 Scrollback。
    pub fn take_committed_lines(&mut self, width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let max_width = width.max(8);

        loop {
            let remaining = &self.buffer[self.committed_bytes..];
            if remaining.is_empty() {
                break;
            }

            if let Some(sf) = self.open_fence.clone() {
                let lang_lower = sf.lang.to_ascii_lowercase();
                let mut consumed = 0usize;
                let mut closed = false;
                for raw_line in remaining.split_inclusive('\n') {
                    if !raw_line.ends_with('\n') {
                        break;
                    }
                    consumed = consumed.saturating_add(raw_line.len());
                    let trimmed = raw_line.trim();
                    if is_fence_closer(trimmed, sf.fence_char, sf.fence_len) {
                        out.push(render_code_fence_footer(max_width, theme));
                        self.open_fence = None;
                        closed = true;
                        break;
                    }
                    let line_text = raw_line.trim_end_matches(['\r', '\n']);
                    out.extend(render_code_fence_body_line(
                        line_text,
                        &lang_lower,
                        max_width,
                        theme,
                    ));
                }
                if consumed == 0 {
                    break;
                }
                self.committed_bytes = self.committed_bytes.saturating_add(consumed);
                if !closed {
                    break;
                }
                continue;
            }

            match scan_commit_step(remaining) {
                CommitStep::CompleteBlock(rel_end) => {
                    let block = &remaining[..rel_end];
                    let rendered = render_markdown(block, max_width, theme);
                    if !rendered.is_empty() {
                        if self.has_emitted_block {
                            out.push(Line::default());
                        }
                        out.extend(rendered);
                        self.has_emitted_block = true;
                    }
                    self.committed_bytes = self.committed_bytes.saturating_add(rel_end);
                }
                CommitStep::StartFenceStream {
                    fence_open_end,
                    fence,
                } => {
                    if self.has_emitted_block {
                        out.push(Line::default());
                    }
                    out.push(render_code_fence_header(&fence.lang, max_width, theme));
                    self.has_emitted_block = true;
                    self.committed_bytes = self.committed_bytes.saturating_add(fence_open_end);
                    self.open_fence = Some(fence);
                }
                CommitStep::None => break,
            }
        }

        out
    }

    /// 渲染尚未提交到 Scrollback 的尾部预览行（用于底部动态视口）。
    pub fn active_tail_lines(&self, width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
        let remaining = &self.buffer[self.committed_bytes..];
        if remaining.is_empty() {
            return Vec::new();
        }
        let max_width = width.max(8);

        if let Some(sf) = &self.open_fence {
            let lang_lower = sf.lang.to_ascii_lowercase();
            let mut out = Vec::new();
            let mut consumed = 0usize;
            let mut closed = false;
            for raw_line in remaining.split_inclusive('\n') {
                consumed = consumed.saturating_add(raw_line.len());
                let trimmed = raw_line.trim();
                if raw_line.ends_with('\n') && is_fence_closer(trimmed, sf.fence_char, sf.fence_len)
                {
                    out.push(render_code_fence_footer(max_width, theme));
                    closed = true;
                    break;
                }
                let line_text = raw_line.trim_end_matches(['\r', '\n']);
                out.extend(render_code_fence_body_line(
                    line_text,
                    &lang_lower,
                    max_width,
                    theme,
                ));
            }
            if closed && consumed < remaining.len() {
                let after = &remaining[consumed..];
                let rest = render_markdown(after, max_width, theme);
                if !rest.is_empty() {
                    out.push(Line::default());
                    out.extend(rest);
                }
            }
            return out;
        }

        render_markdown(remaining, max_width, theme)
    }

    /// 刷新输出剩余所有未提交行并清空缓冲，同时返回完整原始 Markdown。
    pub fn finish(&mut self, width: u16, theme: &ThemePalette) -> (String, Vec<Line<'static>>) {
        let max_width = width.max(8);
        let mut tail = self.take_committed_lines(max_width, theme);

        let remaining = &self.buffer[self.committed_bytes..];
        if let Some(sf) = self.open_fence.take() {
            let lang_lower = sf.lang.to_ascii_lowercase();
            let line_text = remaining.trim_end_matches(['\r', '\n']);
            if !line_text.is_empty()
                && !is_fence_closer(line_text.trim(), sf.fence_char, sf.fence_len)
            {
                tail.extend(render_code_fence_body_line(
                    line_text,
                    &lang_lower,
                    max_width,
                    theme,
                ));
            }
            tail.push(render_code_fence_footer(max_width, theme));
        } else if !remaining.trim().is_empty() {
            let rest = render_markdown(remaining, max_width, theme);
            if !rest.is_empty() {
                if self.has_emitted_block {
                    tail.push(Line::default());
                }
                tail.extend(rest);
            }
        }

        self.committed_bytes = 0;
        self.has_emitted_block = false;
        (std::mem::take(&mut self.buffer), tail)
    }
}

enum CommitStep {
    CompleteBlock(usize),
    StartFenceStream {
        fence_open_end: usize,
        fence: StreamingFence,
    },
    None,
}

fn scan_commit_step(remaining: &str) -> CommitStep {
    let mut active_fence: Option<(usize, usize, StreamingFence, usize)> = None;
    let mut in_table = false;
    let mut byte_pos = 0usize;
    let mut best_block_end: Option<usize> = None;

    for raw_line in remaining.split_inclusive('\n') {
        let line_start = byte_pos;
        byte_pos = byte_pos.saturating_add(raw_line.len());
        if !raw_line.ends_with('\n') {
            break;
        }
        let trimmed = raw_line.trim();

        if let Some((_, _, ref sf, ref mut body_lines)) = active_fence {
            if is_fence_closer(trimmed, sf.fence_char, sf.fence_len) {
                active_fence = None;
                best_block_end = Some(byte_pos);
            } else {
                *body_lines = body_lines.saturating_add(1);
            }
            continue;
        }

        if let Some((fence_char, fence_len, lang)) = parse_fence_opener(raw_line) {
            in_table = false;
            active_fence = Some((
                line_start,
                byte_pos,
                StreamingFence {
                    fence_char,
                    fence_len,
                    lang,
                },
                0,
            ));
            continue;
        }

        if trimmed.starts_with('|') {
            in_table = true;
            continue;
        }

        if in_table {
            if trimmed.is_empty() {
                in_table = false;
                best_block_end = Some(byte_pos);
            } else if !trimmed.contains('|') {
                in_table = false;
            }
            continue;
        }

        if trimmed.is_empty() {
            best_block_end = Some(byte_pos);
        }
    }

    if let Some(end) = best_block_end {
        return CommitStep::CompleteBlock(end);
    }

    if let Some((fence_start, fence_open_end, fence, body_lines)) = active_fence
        && body_lines >= STREAM_CODE_FENCE_CHUNK_LINES
    {
        if fence_start > 0 && !remaining[..fence_start].trim().is_empty() {
            return CommitStep::CompleteBlock(fence_start);
        }
        return CommitStep::StartFenceStream {
            fence_open_end,
            fence,
        };
    }

    CommitStep::None
}

fn parse_fence_opener(raw_line: &str) -> Option<(char, usize, String)> {
    let leading_spaces = raw_line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let trimmed = raw_line.trim();
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first as u8).count();
    if len < 3 {
        return None;
    }
    let info = trimmed[len..].trim();
    if first == '`' && info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("").to_owned();
    Some((first, len, lang))
}

fn is_fence_closer(trimmed: &str, fence_char: char, fence_len: usize) -> bool {
    let count = trimmed
        .bytes()
        .take_while(|&b| b == fence_char as u8)
        .count();
    count >= fence_len && trimmed.len() == count
}

/// 将完整 Markdown 文本按指定列宽渲染为带样式的 [`Line`] 列表。
pub fn render_markdown(input: &str, width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
    let max_width = width.max(8);
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(input, opts);
    let mut renderer = MarkdownRenderer::new(max_width, theme);
    for event in parser {
        renderer.handle_event(event);
    }
    renderer.finish()
}

struct MarkdownRenderer<'a> {
    max_width: u16,
    theme: &'a ThemePalette,
    out: Vec<Line<'static>>,
    cur_spans: Vec<Span<'static>>,
    style_stack: Vec<Style>,
    list_stack: Vec<Option<u64>>,
    in_blockquote: bool,
    code_block: Option<(String, String)>,
    table_state: Option<TableBuilder>,
    heading_level: Option<HeadingLevel>,
    need_list_prefix: bool,
}

impl<'a> MarkdownRenderer<'a> {
    fn new(max_width: u16, theme: &'a ThemePalette) -> Self {
        Self {
            max_width,
            theme,
            out: Vec::new(),
            cur_spans: Vec::new(),
            style_stack: vec![theme.normal],
            list_stack: Vec::new(),
            in_blockquote: false,
            code_block: None,
            table_state: None,
            heading_level: None,
            need_list_prefix: false,
        }
    }

    fn current_style(&self) -> Style {
        self.style_stack
            .last()
            .copied()
            .unwrap_or(self.theme.normal)
    }

    fn flush_paragraph(&mut self) {
        if self.cur_spans.is_empty() {
            return;
        }
        let line = Line::from(std::mem::take(&mut self.cur_spans));
        let list_depth = self.list_stack.len();
        let indent = "  ".repeat(list_depth.saturating_sub(1));
        if self.in_blockquote {
            let prefix = Span::styled(format!("{indent}│ "), self.theme.quote);
            self.out.extend(wrap_line(
                &line,
                self.max_width,
                Some(prefix.clone()),
                Some(&prefix),
            ));
        } else if list_depth > 0 {
            let first = Span::styled(indent.clone(), self.theme.normal);
            let cont = Span::styled(format!("{indent}  "), self.theme.normal);
            self.out
                .extend(wrap_line(&line, self.max_width, Some(first), Some(&cont)));
        } else {
            self.out
                .extend(wrap_line(&line, self.max_width, None, None));
        }
    }

    fn handle_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.on_start(tag),
            Event::End(tag_end) => self.on_end(tag_end),
            Event::Text(txt) => self.on_text(&txt),
            Event::Code(code) => self.on_code(&code),
            Event::TaskListMarker(checked) => {
                self.need_list_prefix = false;
                let marker = if checked { "[✓] " } else { "[ ] " };
                self.cur_spans
                    .push(Span::styled(marker, self.theme.list_bullet));
            }
            Event::SoftBreak => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push('\n');
                } else if self.table_state.is_none() {
                    self.cur_spans.push(Span::styled(" ", self.current_style()));
                }
            }
            Event::HardBreak => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push('\n');
                } else {
                    self.flush_paragraph();
                }
            }
            Event::Rule => {
                self.flush_paragraph();
                let rule_w = usize::from(self.max_width.min(60));
                self.out
                    .push(Line::from(Span::styled("─".repeat(rule_w), self.theme.dim)));
                self.out.push(Line::default());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push_str(&html);
                } else {
                    self.cur_spans
                        .push(Span::styled(html.into_string(), self.theme.dim));
                }
            }
            _ => {}
        }
    }

    fn on_start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush_paragraph();
                self.heading_level = Some(level);
                let h_style = match level {
                    HeadingLevel::H1 => self.theme.heading_1,
                    HeadingLevel::H2 => self.theme.heading_2,
                    _ => self.theme.heading_3,
                };
                self.style_stack.push(h_style);
            }
            Tag::BlockQuote(_) => {
                self.flush_paragraph();
                self.in_blockquote = true;
                self.style_stack.push(self.theme.quote);
            }
            Tag::CodeBlock(kind) => {
                self.flush_paragraph();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code_block = Some((lang, String::new()));
            }
            Tag::List(start) => {
                self.flush_paragraph();
                self.list_stack.push(start);
            }
            Tag::Item => {
                self.flush_paragraph();
                self.need_list_prefix = true;
            }
            Tag::Emphasis => {
                let next = self.current_style().add_modifier(Modifier::ITALIC);
                self.style_stack.push(next);
            }
            Tag::Strong => {
                let next = self.current_style().add_modifier(Modifier::BOLD);
                self.style_stack.push(next);
            }
            Tag::Strikethrough => {
                let next = self.current_style().add_modifier(Modifier::CROSSED_OUT);
                self.style_stack.push(next);
            }
            Tag::Link { .. } => {
                let next = self.theme.accent.add_modifier(Modifier::UNDERLINED);
                self.style_stack.push(next);
            }
            Tag::Table(_) => {
                self.flush_paragraph();
                self.table_state = Some(TableBuilder::default());
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(tb) = &mut self.table_state {
                    tb.start_row();
                }
            }
            Tag::TableCell => {
                if let Some(tb) = &mut self.table_state {
                    tb.start_cell();
                }
            }
            _ => {}
        }
    }

    fn on_end(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::Heading(_) => {
                self.style_stack.pop();
                self.heading_level = None;
                self.flush_paragraph();
                self.out.push(Line::default());
            }
            TagEnd::Paragraph => {
                self.flush_paragraph();
                if self.list_stack.is_empty() && !self.in_blockquote {
                    self.out.push(Line::default());
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_paragraph();
                self.style_stack.pop();
                self.in_blockquote = false;
                self.out.push(Line::default());
            }
            TagEnd::CodeBlock => {
                if let Some((lang, code)) = self.code_block.take() {
                    self.out.extend(render_fenced_code_block(
                        &lang,
                        &code,
                        self.max_width,
                        self.theme,
                    ));
                    self.out.push(Line::default());
                }
            }
            TagEnd::List(_) => {
                self.flush_paragraph();
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.out.push(Line::default());
                }
            }
            TagEnd::Item => {
                self.flush_paragraph();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link
                if self.style_stack.len() > 1 =>
            {
                self.style_stack.pop();
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(tb) = &mut self.table_state {
                    tb.end_row();
                }
            }
            TagEnd::TableCell => {
                if let Some(tb) = &mut self.table_state {
                    tb.end_cell();
                }
            }
            TagEnd::Table => {
                if let Some(tb) = self.table_state.take() {
                    self.out.extend(tb.render(self.max_width, self.theme));
                    self.out.push(Line::default());
                }
            }
            _ => {}
        }
    }

    fn on_text(&mut self, txt: &str) {
        if let Some((_, code)) = &mut self.code_block {
            code.push_str(txt);
            return;
        }
        if let Some(tb) = &mut self.table_state {
            tb.push_text(txt);
            return;
        }
        if self.need_list_prefix {
            self.need_list_prefix = false;
            push_list_bullet(&mut self.cur_spans, &mut self.list_stack, self.theme);
        }
        if let Some(lvl) = self.heading_level.take() {
            let hashes = match lvl {
                HeadingLevel::H1 => "# ",
                HeadingLevel::H2 => "## ",
                HeadingLevel::H3 => "### ",
                _ => "#### ",
            };
            self.cur_spans
                .push(Span::styled(hashes, self.current_style()));
        }
        self.cur_spans
            .push(Span::styled(txt.to_owned(), self.current_style()));
    }

    fn on_code(&mut self, code: &str) {
        if let Some(tb) = &mut self.table_state {
            tb.push_text(&format!("`{code}`"));
            return;
        }
        if self.need_list_prefix {
            self.need_list_prefix = false;
            push_list_bullet(&mut self.cur_spans, &mut self.list_stack, self.theme);
        }
        self.cur_spans
            .push(Span::styled(format!("`{code}`"), self.theme.code_inline));
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_paragraph();
        while self.out.last().is_some_and(|l| l.spans.is_empty()) {
            self.out.pop();
        }
        self.out
    }
}

fn push_list_bullet(
    spans: &mut Vec<Span<'static>>,
    list_stack: &mut [Option<u64>],
    theme: &ThemePalette,
) {
    let label = match list_stack.last_mut() {
        Some(Some(num)) => {
            let s = format!("{num}. ");
            *num = num.saturating_add(1);
            s
        }
        _ => "• ".to_owned(),
    };
    spans.push(Span::styled(label, theme.list_bullet));
}

fn render_code_fence_header(lang: &str, max_width: u16, theme: &ThemePalette) -> Line<'static> {
    let max_w = max_width.max(8);
    let header_label = if lang.is_empty() {
        "┌─ code ".to_owned()
    } else {
        format!("┌─ {lang} ")
    };
    let fill_len = usize::from(max_w.min(72)).saturating_sub(display_width(&header_label));
    Line::from(vec![
        Span::styled(header_label, theme.code_lang),
        Span::styled("─".repeat(fill_len), theme.code_fence),
    ])
}

fn render_code_fence_body_line(
    raw: &str,
    lang_lower: &str,
    max_width: u16,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let inner_w = max_width.max(8).saturating_sub(2).max(4);
    let highlighted = highlight_code_line(raw, lang_lower, theme);
    wrap_line(
        &highlighted,
        inner_w,
        Some(Span::styled("│ ", theme.code_fence)),
        Some(&Span::styled("│ ", theme.code_fence)),
    )
}

fn render_code_fence_footer(max_width: u16, theme: &ThemePalette) -> Line<'static> {
    let bottom_w = usize::from(max_width.clamp(8, 72)).saturating_sub(1);
    Line::from(Span::styled(
        format!("└{}", "─".repeat(bottom_w)),
        theme.code_fence,
    ))
}

fn render_fenced_code_block(
    lang: &str,
    code: &str,
    max_width: u16,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    out.push(render_code_fence_header(lang, max_width, theme));

    let lang_lower = lang.to_ascii_lowercase();
    let raw_lines: Vec<&str> = code.trim_end_matches('\n').lines().collect();
    let body_lines = if raw_lines.is_empty() {
        vec![""]
    } else {
        raw_lines
    };
    for raw in body_lines {
        out.extend(render_code_fence_body_line(
            raw,
            &lang_lower,
            max_width,
            theme,
        ));
    }

    out.push(render_code_fence_footer(max_width, theme));
    out
}

fn highlight_code_line(line: &str, lang: &str, theme: &ThemePalette) -> Line<'static> {
    if matches!(lang, "diff" | "patch") {
        let style = if line.starts_with('+') && !line.starts_with("+++") {
            theme.diff_add
        } else if line.starts_with('-') && !line.starts_with("---") {
            theme.diff_del
        } else if line.starts_with("@@") {
            theme.diff_hunk
        } else {
            theme.normal
        };
        return Line::from(Span::styled(line.to_owned(), style));
    }

    let comment_prefix = match lang {
        "python" | "py" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" => Some("#"),
        "rust" | "rs" | "ts" | "tsx" | "js" | "jsx" | "go" | "c" | "cpp" | "java" => Some("//"),
        _ => None,
    };

    let mut spans = Vec::new();
    let mut rest = line;
    let mut code_part = line;
    let mut comment_part: Option<&str> = None;

    if let Some(cp) = comment_prefix
        && let Some(idx) = find_unquoted_comment(rest, cp)
    {
        code_part = &rest[..idx];
        comment_part = Some(&rest[idx..]);
    }
    let _ = &mut rest;

    tokenize_code_segment(code_part, lang, theme, &mut spans);
    if let Some(comment) = comment_part {
        spans.push(Span::styled(comment.to_owned(), theme.code_comment));
    }
    Line::from(spans)
}

fn find_unquoted_comment(line: &str, prefix: &str) -> Option<usize> {
    let mut in_quote: Option<char> = None;
    let mut escape = false;
    for (idx, ch) in line.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if ch == '\\' && in_quote.is_some() {
            escape = true;
            continue;
        }
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            continue;
        }
        if line[idx..].starts_with(prefix) {
            return Some(idx);
        }
    }
    None
}

fn tokenize_code_segment(
    segment: &str,
    lang: &str,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) {
    let mut idx = 0usize;
    let bytes = segment.as_bytes();
    while idx < bytes.len() {
        let ch = segment[idx..].chars().next().unwrap_or(' ');
        if ch == '"' || (ch == '\'' && lang != "rust" && lang != "rs") {
            let start = idx;
            idx += ch.len_utf8();
            let mut esc = false;
            while idx < bytes.len() {
                let c = segment[idx..].chars().next().unwrap_or(' ');
                idx += c.len_utf8();
                if esc {
                    esc = false;
                    continue;
                }
                if c == '\\' {
                    esc = true;
                } else if c == ch {
                    break;
                }
            }
            spans.push(Span::styled(
                segment[start..idx].to_owned(),
                theme.code_string,
            ));
            continue;
        }

        if ch.is_ascii_digit() {
            let start = idx;
            while idx < bytes.len() {
                let c = segment[idx..].chars().next().unwrap_or(' ');
                if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
                    idx += c.len_utf8();
                } else {
                    break;
                }
            }
            spans.push(Span::styled(
                segment[start..idx].to_owned(),
                theme.code_number,
            ));
            continue;
        }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = idx;
            while idx < bytes.len() {
                let c = segment[idx..].chars().next().unwrap_or(' ');
                if c.is_ascii_alphanumeric() || c == '_' {
                    idx += c.len_utf8();
                } else {
                    break;
                }
            }
            let word = &segment[start..idx];
            let style = if is_keyword(word, lang) {
                theme.code_keyword
            } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                theme.code_type
            } else {
                theme.normal
            };
            spans.push(Span::styled(word.to_owned(), style));
            continue;
        }

        let start = idx;
        idx += ch.len_utf8();
        while idx < bytes.len() {
            let next = segment[idx..].chars().next().unwrap_or(' ');
            if next == '"'
                || next == '\''
                || next.is_ascii_digit()
                || next.is_ascii_alphabetic()
                || next == '_'
            {
                break;
            }
            idx += next.len_utf8();
        }
        spans.push(Span::styled(segment[start..idx].to_owned(), theme.normal));
    }
}

fn is_keyword(word: &str, lang: &str) -> bool {
    match lang {
        "rust" | "rs" => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "pub"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "for"
                | "in"
                | "while"
                | "loop"
                | "if"
                | "else"
                | "match"
                | "return"
                | "async"
                | "await"
                | "use"
                | "mod"
                | "crate"
                | "self"
                | "Self"
                | "const"
                | "type"
                | "where"
                | "true"
                | "false"
        ),
        "python" | "py" => matches!(
            word,
            "def"
                | "class"
                | "import"
                | "from"
                | "as"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "return"
                | "yield"
                | "async"
                | "await"
                | "with"
                | "try"
                | "except"
                | "True"
                | "False"
                | "None"
        ),
        "ts" | "tsx" | "js" | "jsx" => matches!(
            word,
            "function"
                | "const"
                | "let"
                | "var"
                | "type"
                | "interface"
                | "export"
                | "import"
                | "from"
                | "if"
                | "else"
                | "for"
                | "while"
                | "return"
                | "async"
                | "await"
                | "true"
                | "false"
                | "null"
                | "undefined"
        ),
        "json" | "toml" | "yaml" | "yml" => {
            matches!(word, "true" | "false" | "null")
        }
        "sh" | "bash" | "zsh" => matches!(
            word,
            "if" | "then" | "else" | "fi" | "for" | "do" | "done" | "case" | "esac" | "export"
        ),
        _ => false,
    }
}

#[derive(Default)]
struct TableBuilder {
    rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    current_cell: String,
}

impl TableBuilder {
    fn start_row(&mut self) {
        self.current_row.clear();
    }

    fn end_row(&mut self) {
        if !self.current_row.is_empty() {
            self.rows.push(std::mem::take(&mut self.current_row));
        }
    }

    fn start_cell(&mut self) {
        self.current_cell.clear();
    }

    fn end_cell(&mut self) {
        self.current_row
            .push(std::mem::take(&mut self.current_cell).trim().to_owned());
    }

    fn push_text(&mut self, txt: &str) {
        self.current_cell.push_str(txt);
    }

    fn render(self, max_width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
        if self.rows.is_empty() {
            return Vec::new();
        }
        let col_count = self.rows.iter().map(Vec::len).max().unwrap_or(0);
        if col_count == 0 {
            return Vec::new();
        }
        let mut widths = vec![3usize; col_count];
        for row in &self.rows {
            for (idx, cell) in row.iter().enumerate() {
                widths[idx] = widths[idx].max(display_width(cell));
            }
        }
        let overhead = col_count.saturating_mul(3).saturating_add(1);
        let budget = usize::from(max_width)
            .saturating_sub(overhead)
            .max(col_count);
        let total_w: usize = widths.iter().sum();
        if total_w > budget {
            let per_col = (budget / col_count).max(3);
            for w in &mut widths {
                *w = (*w).min(per_col);
            }
        }

        let mut out = Vec::with_capacity(self.rows.len() + 1);
        for (row_idx, row) in self.rows.iter().enumerate() {
            let mut spans = vec![Span::styled("│ ", theme.code_fence)];
            for (col_idx, col_w) in widths.iter().enumerate() {
                let raw = row.get(col_idx).map_or("", String::as_str);
                let cell = truncate_str_to_width(raw, *col_w);
                let pad = col_w.saturating_sub(display_width(&cell));
                let style = if row_idx == 0 {
                    theme.bold
                } else {
                    theme.normal
                };
                spans.push(Span::styled(format!("{cell}{}", " ".repeat(pad)), style));
                spans.push(Span::styled(" │ ", theme.code_fence));
            }
            out.push(Line::from(spans));
            if row_idx == 0 {
                let sep: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                out.push(Line::from(Span::styled(
                    format!("├─{}─┤", sep.join("─┼─")),
                    theme.code_fence,
                )));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_markdown_commits_completed_blocks_and_fences() {
        let theme = ThemePalette::adaptive(true);
        let mut stream = MarkdownStreamCollector::new();

        stream.push_delta("# Title\n\nFirst paragraph");
        let lines1 = stream.take_committed_lines(60, &theme);
        assert_ne!(lines1, Vec::new());
        assert_ne!(stream.active_tail_lines(60, &theme), Vec::new());

        stream.push_delta(" continued.\n\n```rust\nlet x = 42;\n```\n\n");
        let lines2 = stream.take_committed_lines(60, &theme);
        assert!(lines2.len() >= 4);

        let (full, rest) = stream.finish(60, &theme);
        assert!(full.contains("let x = 42;"));
        assert_eq!(rest, Vec::new());
    }

    #[test]
    fn renders_tables_lists_and_blockquotes_within_width() {
        let theme = ThemePalette::adaptive(false);
        let md =
            "- item one\n- [x] done\n\n| ColA | ColB |\n|---|---|\n| foo | bar |\n\n> quoted line";
        let lines = render_markdown(md, 40, &theme);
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
        assert!(joined.contains("• item one"));
        assert!(joined.contains("[✓] done"));
        assert!(joined.contains("ColA"));
        assert!(joined.contains("│ quoted line"));
    }

    fn lines_to_text(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn incremental_long_code_fence_preserves_every_line_and_single_frame() {
        let theme = ThemePalette::adaptive(true);
        let mut stream = MarkdownStreamCollector::new();
        let mut emitted = Vec::new();

        stream.push_delta("Intro line\n```rust\n");
        emitted.extend(stream.take_committed_lines(60, &theme));

        for chunk_start in (1..=30).step_by(3) {
            for i in chunk_start..(chunk_start + 3).min(31) {
                stream.push_delta(&format!("let v_{i} = {i}; // line {i}\n"));
            }
            emitted.extend(stream.take_committed_lines(60, &theme));
        }

        // 流式未闭合期间尾部预览不应重复标题，且行内容不丢失
        let tail_during = lines_to_text(&stream.active_tail_lines(60, &theme));
        assert!(tail_during.iter().all(|l| !l.contains("┌─ rust")));

        stream.push_delta("```\n\nDone.\n");
        emitted.extend(stream.take_committed_lines(60, &theme));
        let (_, final_rest) = stream.finish(60, &theme);
        emitted.extend(final_rest);

        let all = lines_to_text(&emitted);
        let headers = all.iter().filter(|l| l.contains("┌─ rust")).count();
        let footers = all.iter().filter(|l| l.starts_with('└')).count();
        assert_eq!(headers, 1, "expected exactly 1 header in {all:#?}");
        assert_eq!(footers, 1, "expected exactly 1 footer in {all:#?}");
        for i in 1..=30 {
            let needle = format!("let v_{i} = {i};");
            assert!(
                all.iter().any(|l| l.contains(&needle)),
                "missing {needle} in streamed output"
            );
        }
        assert!(all.iter().any(|l| l.contains("Intro line")));
        assert!(all.iter().any(|l| l.contains("Done.")));
    }

    #[test]
    fn incremental_markdown_handles_resize_tilde_and_nested_fences() {
        let theme = ThemePalette::adaptive(false);
        let mut stream = MarkdownStreamCollector::new();
        let mut emitted = Vec::new();

        stream.push_delta("# Alpha\n\nFirst block wraps cleanly across narrow widths.\n\n");
        emitted.extend(stream.take_committed_lines(80, &theme));

        stream.push_delta("Second block wraps differently after resize.\n\n");
        emitted.extend(stream.take_committed_lines(30, &theme));

        // 4 反引号围栏包含内部 3 反引号，以及 ~~~ 围栏
        stream.push_delta("````markdown\n");
        for i in 1..=14 {
            if i == 5 {
                stream.push_delta("```rust\n");
            } else if i == 7 {
                stream.push_delta("```\n");
            } else {
                stream.push_delta(&format!("outer line {i}\n"));
            }
            emitted.extend(stream.take_committed_lines(60, &theme));
        }
        stream.push_delta("````\n\n~~~sh\necho hi\n~~~\n");
        let (_, tail) = stream.finish(60, &theme);
        emitted.extend(tail);

        let all = lines_to_text(&emitted).join("\n");
        assert_eq!(all.matches("First block").count(), 1);
        assert_eq!(all.matches("Second block").count(), 1);
        assert!(all.contains("outer line 1"));
        assert!(all.contains("outer line 14"));
        assert!(all.contains("echo hi"));
    }
}
