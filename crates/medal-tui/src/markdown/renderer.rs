//! 基于 `pulldown-cmark` 的块级与行内 Markdown 排版渲染核心（标题、引用、Callout、列表、链接、图片与表格）。

use pulldown_cmark::{
    BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::ThemePalette;
use crate::wrap::{VisualLineMeta, display_width, truncate_str_to_width, wrap_line_with_meta};

use super::MarkdownRenderOptions;
use super::code_block::render_fenced_code_block_with_meta;
use super::table::TableBuilder;

const MAX_LINK_URL_DISPLAY: usize = 64;

/// 按自定义 [`MarkdownRenderOptions`] 渲染 Markdown 并附带软折与装饰槽元数据。
pub(crate) fn render_markdown_with_meta(
    input: &str,
    width: u16,
    theme: &ThemePalette,
    render_opts: MarkdownRenderOptions,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let max_width = width.max(8);
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let parser = Parser::new_ext(input, opts);
    let mut renderer = MarkdownRenderer::new(max_width, theme, render_opts);
    for event in parser {
        renderer.handle_event(event);
    }
    renderer.finish_with_meta()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalloutKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl CalloutKind {
    fn from_gfm(kind: BlockQuoteKind) -> Self {
        match kind {
            BlockQuoteKind::Note => Self::Note,
            BlockQuoteKind::Tip => Self::Tip,
            BlockQuoteKind::Important => Self::Important,
            BlockQuoteKind::Warning => Self::Warning,
            BlockQuoteKind::Caution => Self::Caution,
        }
    }

    fn parse_prefix(raw: &str) -> Option<(Self, &str)> {
        let trimmed = raw.trim_start();
        let (kind, tag) = [
            (Self::Note, "[!NOTE]"),
            (Self::Tip, "[!TIP]"),
            (Self::Important, "[!IMPORTANT]"),
            (Self::Warning, "[!WARNING]"),
            (Self::Caution, "[!CAUTION]"),
        ]
        .into_iter()
        .find(|(_, marker)| {
            trimmed
                .get(..marker.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(marker))
        })?;
        let after = &trimmed[tag.len()..];
        let rest = after
            .strip_prefix('\n')
            .or_else(|| after.strip_prefix("\r\n"))
            .unwrap_or_else(|| after.trim_start_matches(' '));
        Some((kind, rest))
    }

    const fn header_badge(self) -> (&'static str, &'static str) {
        match self {
            Self::Note => ("ℹ", "NOTE"),
            Self::Tip => ("✦", "TIP"),
            Self::Important => ("⚑", "IMPORTANT"),
            Self::Warning => ("⚠", "WARNING"),
            Self::Caution => ("✖", "CAUTION"),
        }
    }

    const fn style(self, theme: &ThemePalette) -> Style {
        match self {
            Self::Note => theme.callout_note,
            Self::Tip => theme.callout_tip,
            Self::Important => theme.callout_important,
            Self::Warning => theme.callout_warn,
            Self::Caution => theme.callout_caution,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BlockquoteFrame {
    callout: Option<CalloutKind>,
    checked_marker: bool,
}

#[derive(Debug, Clone)]
struct LinkState {
    url: String,
    label: String,
}

struct MarkdownRenderer<'a> {
    max_width: u16,
    theme: &'a ThemePalette,
    render_opts: MarkdownRenderOptions,
    out: Vec<(Line<'static>, VisualLineMeta)>,
    cur_spans: Vec<Span<'static>>,
    style_stack: Vec<Style>,
    list_stack: Vec<Option<u64>>,
    quote_stack: Vec<BlockquoteFrame>,
    code_block: Option<(String, String)>,
    table_state: Option<TableBuilder>,
    pending_heading: Option<HeadingLevel>,
    active_heading: Option<HeadingLevel>,
    heading_chars: usize,
    need_list_prefix: bool,
    link_stack: Vec<LinkState>,
    image_stack: Vec<LinkState>,
}

impl<'a> MarkdownRenderer<'a> {
    fn new(max_width: u16, theme: &'a ThemePalette, render_opts: MarkdownRenderOptions) -> Self {
        Self {
            max_width,
            theme,
            render_opts,
            out: Vec::new(),
            cur_spans: Vec::new(),
            style_stack: vec![theme.normal],
            list_stack: Vec::new(),
            quote_stack: Vec::new(),
            code_block: None,
            table_state: None,
            pending_heading: None,
            active_heading: None,
            heading_chars: 0,
            need_list_prefix: false,
            link_stack: Vec::new(),
            image_stack: Vec::new(),
        }
    }

    fn current_style(&self) -> Style {
        self.style_stack
            .last()
            .copied()
            .unwrap_or(self.theme.normal)
    }

    fn quote_prefix(&self) -> Option<Span<'static>> {
        if self.quote_stack.is_empty() {
            return None;
        }
        let indent = "  ".repeat(self.list_stack.len().saturating_sub(1));
        if let Some(callout) = self.quote_stack.last().and_then(|q| q.callout) {
            let depth_bars = self.quote_stack.len().saturating_sub(1);
            let outer = "│ ".repeat(depth_bars);
            return Some(Span::styled(
                format!("{indent}{outer}┃ "),
                callout.style(self.theme),
            ));
        }
        let bars = "│ ".repeat(self.quote_stack.len());
        Some(Span::styled(format!("{indent}{bars}"), self.theme.quote))
    }

    fn push_hard_line(&mut self, line: Line<'static>) {
        self.out.push((line, VisualLineMeta::default()));
    }

    fn flush_paragraph(&mut self) {
        if self.cur_spans.is_empty() {
            return;
        }
        let line = Line::from(std::mem::take(&mut self.cur_spans));
        let list_depth = self.list_stack.len();
        if let Some(prefix) = self.quote_prefix() {
            self.out.extend(wrap_line_with_meta(
                &line,
                self.max_width,
                Some(prefix.clone()),
                Some(&prefix),
                false,
            ));
        } else if list_depth > 0 {
            let indent = "  ".repeat(list_depth.saturating_sub(1));
            let first = Span::styled(indent.clone(), self.theme.normal);
            let cont = Span::styled(format!("{indent}  "), self.theme.normal);
            self.out.extend(wrap_line_with_meta(
                &line,
                self.max_width,
                Some(first),
                Some(&cont),
                false,
            ));
        } else {
            self.out.extend(wrap_line_with_meta(
                &line,
                self.max_width,
                None,
                None,
                false,
            ));
        }
    }

    fn emit_callout_header(&mut self, kind: CalloutKind) {
        let (icon, label) = kind.header_badge();
        let style = kind.style(self.theme);
        let indent = "  ".repeat(self.list_stack.len().saturating_sub(1));
        let depth_bars = self.quote_stack.len().saturating_sub(1);
        let outer = "│ ".repeat(depth_bars);
        self.push_hard_line(Line::from(Span::styled(
            format!("{indent}{outer}┃ {icon} {label}"),
            style,
        )));
    }

    fn ensure_heading_prefix(&mut self) {
        if let Some(lvl) = self.pending_heading.take() {
            let glyph = match lvl {
                HeadingLevel::H1 => "▌ ",
                HeadingLevel::H2 => "◆ ",
                HeadingLevel::H3 => "▸ ",
                _ => "· ",
            };
            self.cur_spans
                .push(Span::styled(glyph, self.current_style()));
            self.heading_chars = self.heading_chars.saturating_add(display_width(glyph));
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
                let (marker, style) = if checked {
                    ("☑ ", self.theme.success)
                } else {
                    ("☐ ", self.theme.dim)
                };
                self.cur_spans.push(Span::styled(marker, style));
            }
            Event::SoftBreak => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push('\n');
                } else if let Some(tb) = &mut self.table_state {
                    tb.push_span(Span::raw(" "));
                } else {
                    self.cur_spans.push(Span::styled(" ", self.current_style()));
                }
            }
            Event::HardBreak => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push('\n');
                } else if let Some(tb) = &mut self.table_state {
                    tb.push_span(Span::raw("\n"));
                } else {
                    self.flush_paragraph();
                }
            }
            Event::Rule => {
                self.flush_paragraph();
                let rule_w = usize::from(self.max_width.min(60));
                self.push_hard_line(Line::from(Span::styled(
                    "─".repeat(rule_w),
                    self.theme.divider,
                )));
                self.push_hard_line(Line::default());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push_str(&html);
                } else if let Some(tb) = &mut self.table_state {
                    tb.push_span(Span::styled(html.into_string(), self.theme.dim));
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
                self.pending_heading = Some(level);
                self.active_heading = Some(level);
                self.heading_chars = 0;
                let h_style = match level {
                    HeadingLevel::H1 => self.theme.heading_1,
                    HeadingLevel::H2 => self.theme.heading_2,
                    _ => self.theme.heading_3,
                };
                self.style_stack.push(h_style);
            }
            Tag::BlockQuote(gfm_kind) => {
                self.flush_paragraph();
                let callout = gfm_kind.map(CalloutKind::from_gfm);
                self.quote_stack.push(BlockquoteFrame {
                    callout,
                    checked_marker: callout.is_some(),
                });
                let style = if callout.is_some() {
                    self.theme.normal
                } else {
                    self.theme.quote
                };
                self.style_stack.push(style);
                if let Some(c) = callout {
                    self.emit_callout_header(c);
                }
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
            Tag::Link { dest_url, .. } => {
                self.link_stack.push(LinkState {
                    url: dest_url.into_string(),
                    label: String::new(),
                });
                let next = self.theme.accent.add_modifier(Modifier::UNDERLINED);
                self.style_stack.push(next);
            }
            Tag::Image { dest_url, .. } => {
                self.image_stack.push(LinkState {
                    url: dest_url.into_string(),
                    label: String::new(),
                });
            }
            Tag::Table(alignments) => {
                self.flush_paragraph();
                self.table_state = Some(TableBuilder::new(alignments));
            }
            Tag::TableHead => {
                self.style_stack.push(self.theme.table_header);
                if let Some(tb) = &mut self.table_state {
                    tb.start_row();
                }
            }
            Tag::TableRow => {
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
                self.pending_heading = None;
                let lvl = self.active_heading.take();
                self.flush_paragraph();
                if lvl == Some(HeadingLevel::H1) && self.heading_chars > 0 {
                    let rule_w = self.heading_chars.min(usize::from(self.max_width));
                    self.push_hard_line(Line::from(Span::styled(
                        "─".repeat(rule_w),
                        self.theme.divider,
                    )));
                }
                self.heading_chars = 0;
                self.push_hard_line(Line::default());
            }
            TagEnd::Paragraph => {
                self.flush_paragraph();
                if self.list_stack.is_empty() && self.quote_stack.is_empty() {
                    self.push_hard_line(Line::default());
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_paragraph();
                self.style_stack.pop();
                self.quote_stack.pop();
                if self.quote_stack.is_empty() {
                    self.push_hard_line(Line::default());
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, code)) = self.code_block.take() {
                    let indent = self.list_stack.len().saturating_mul(2);
                    self.out.extend(render_fenced_code_block_with_meta(
                        &lang,
                        &code,
                        indent,
                        self.max_width,
                        self.theme,
                        self.render_opts,
                    ));
                    self.push_hard_line(Line::default());
                }
            }
            TagEnd::List(_) => {
                self.flush_paragraph();
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.push_hard_line(Line::default());
                }
            }
            TagEnd::Item => self.flush_paragraph(),
            TagEnd::Link => {
                if self.style_stack.len() > 1 {
                    self.style_stack.pop();
                }
                self.finish_link_tag();
            }
            TagEnd::Image => {
                self.finish_image_tag();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough
                if self.style_stack.len() > 1 =>
            {
                self.style_stack.pop();
            }
            TagEnd::TableHead => {
                if self.style_stack.len() > 1 {
                    self.style_stack.pop();
                }
                if let Some(tb) = &mut self.table_state {
                    tb.end_row();
                }
            }
            TagEnd::TableRow => {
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
                    for line in tb.render(self.max_width, self.theme) {
                        self.push_hard_line(line);
                    }
                    self.push_hard_line(Line::default());
                }
            }
            _ => {}
        }
    }

    fn push_inline_token(&mut self, text: String, style: Style) {
        if let Some(tb) = &mut self.table_state {
            tb.push_span(Span::styled(text, style));
            return;
        }
        if self.need_list_prefix {
            self.need_list_prefix = false;
            push_list_bullet(&mut self.cur_spans, &mut self.list_stack, self.theme);
        }
        self.ensure_heading_prefix();
        if self.active_heading.is_some() {
            self.heading_chars = self.heading_chars.saturating_add(display_width(&text));
        }
        self.cur_spans.push(Span::styled(text, style));
    }

    fn finish_link_tag(&mut self) {
        let Some(link) = self.link_stack.pop() else {
            return;
        };
        let clean_url = link.url.trim();
        let clean_lbl = link.label.trim();
        if !clean_url.is_empty()
            && clean_lbl != clean_url
            && clean_url.strip_prefix("mailto:") != Some(clean_lbl)
        {
            let shown = truncate_str_to_width(clean_url, MAX_LINK_URL_DISPLAY);
            self.push_inline_token(format!(" ({shown})"), self.theme.link_url);
        }
    }

    fn finish_image_tag(&mut self) {
        let Some(img) = self.image_stack.pop() else {
            return;
        };
        let clean_url = img.url.trim();
        let clean_alt = img.label.trim();
        let label = if clean_alt.is_empty() {
            "[img]".to_owned()
        } else {
            format!("[img: {clean_alt}]")
        };
        self.push_inline_token(label, self.theme.dim);
        if !clean_url.is_empty() {
            let shown = truncate_str_to_width(clean_url, MAX_LINK_URL_DISPLAY);
            self.push_inline_token(format!(" ({shown})"), self.theme.link_url);
        }
    }

    fn on_text(&mut self, txt: &str) {
        if let Some((_, code)) = &mut self.code_block {
            code.push_str(txt);
            return;
        }
        if let Some(img) = self.image_stack.last_mut() {
            img.label.push_str(txt);
            return;
        }
        if let Some(top) = self.link_stack.last_mut() {
            top.label.push_str(txt);
        }
        let style = self.current_style();
        if let Some(tb) = &mut self.table_state {
            tb.push_span(Span::styled(txt.to_owned(), style));
            return;
        }

        let mut text_slice = txt;
        if let Some(frame) = self.quote_stack.last_mut()
            && !frame.checked_marker
        {
            frame.checked_marker = true;
            if let Some((kind, rest)) = CalloutKind::parse_prefix(txt) {
                frame.callout = Some(kind);
                if let Some(top) = self.style_stack.last_mut()
                    && *top == self.theme.quote
                {
                    *top = self.theme.normal;
                }
                self.emit_callout_header(kind);
                text_slice = rest;
                if text_slice.is_empty() {
                    return;
                }
            }
        }

        if self.need_list_prefix {
            self.need_list_prefix = false;
            push_list_bullet(&mut self.cur_spans, &mut self.list_stack, self.theme);
        }
        self.ensure_heading_prefix();
        if self.active_heading.is_some() {
            self.heading_chars = self.heading_chars.saturating_add(display_width(text_slice));
        }
        self.cur_spans
            .push(Span::styled(text_slice.to_owned(), self.current_style()));
    }

    fn on_code(&mut self, code: &str) {
        if let Some(img) = self.image_stack.last_mut() {
            img.label.push_str(code);
            return;
        }
        if let Some(top) = self.link_stack.last_mut() {
            top.label.push_str(code);
        }
        let rendered = if self.theme.use_color {
            code.to_owned()
        } else {
            format!("`{code}`")
        };
        if let Some(tb) = &mut self.table_state {
            tb.push_span(Span::styled(rendered, self.theme.code_inline));
            return;
        }
        if self.need_list_prefix {
            self.need_list_prefix = false;
            push_list_bullet(&mut self.cur_spans, &mut self.list_stack, self.theme);
        }
        self.ensure_heading_prefix();
        if self.active_heading.is_some() {
            self.heading_chars = self.heading_chars.saturating_add(display_width(&rendered));
        }
        self.cur_spans
            .push(Span::styled(rendered, self.theme.code_inline));
    }

    fn finish_with_meta(mut self) -> Vec<(Line<'static>, VisualLineMeta)> {
        self.flush_paragraph();
        while self.out.last().is_some_and(|(l, _)| l.spans.is_empty()) {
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
    let depth = list_stack.len();
    let label = match list_stack.last_mut() {
        Some(Some(num)) => {
            let s = format!("{num}. ");
            *num = num.saturating_add(1);
            s
        }
        _ => match depth {
            1 => "• ".to_owned(),
            2 => "◦ ".to_owned(),
            _ => "▪ ".to_owned(),
        },
    };
    spans.push(Span::styled(label, theme.list_bullet));
}
