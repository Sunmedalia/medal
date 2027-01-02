//! Cached `pulldown_cmark` + `syntect` Markdown parser and bare-GPUI block renderer.
//!
//! Parsing and syntax highlighting are memoized inside a thread-safe bounded LRU cache keyed by
//! [`MarkdownCacheKey`] so scrolling virtualized transcripts reuses pre-highlighted blocks without
//! re-parsing on every frame.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{
    AnyElement, App, ClipboardItem, Div, ElementId, Font, FontStyle, FontWeight, Hsla,
    InteractiveElement as _, InteractiveText, IntoElement, ParentElement as _, SharedString,
    Stateful, StatefulInteractiveElement as _, StrikethroughStyle, Styled as _, StyledText,
    TextRun, UnderlineStyle, Window, div, font, px, relative,
};
use pulldown_cmark::{
    Alignment as CmarkAlignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};

use crate::theme::MedalTheme;
use crate::ui::primitives::MarkdownCacheKey;
use crate::ui::primitives::chrome;
use crate::ui::primitives::syntax::{self, HighlightedCodeLine};

/// Default maximum number of parsed Markdown documents retained in the process-global LRU cache.
pub const DEFAULT_MARKDOWN_CACHE_CAPACITY: usize = 256;

/// Optional callback invoked when the user clicks a fenced code block's `Copy` button.
pub type CopyCodeHandler = Arc<dyn Fn(&str, &mut Window, &mut App) + Send + Sync>;

static MARKDOWN_CACHE: OnceLock<Mutex<MarkdownCache>> = OnceLock::new();

/// Compact bitflag set representing inline Markdown formatting modifiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct InlineStyle {
    bits: u8,
}

impl InlineStyle {
    const BOLD: u8 = 1 << 0;
    const ITALIC: u8 = 1 << 1;
    const STRIKETHROUGH: u8 = 1 << 2;
    const CODE: u8 = 1 << 3;

    /// Returns `true` if bold styling is active.
    pub const fn is_bold(self) -> bool {
        (self.bits & Self::BOLD) != 0
    }

    /// Returns `true` if italic styling is active.
    pub const fn is_italic(self) -> bool {
        (self.bits & Self::ITALIC) != 0
    }

    /// Returns `true` if strikethrough styling is active.
    pub const fn is_strikethrough(self) -> bool {
        (self.bits & Self::STRIKETHROUGH) != 0
    }

    /// Returns `true` if inline monospace code styling is active.
    pub const fn is_code(self) -> bool {
        (self.bits & Self::CODE) != 0
    }

    /// Return a copy with bold enabled.
    #[must_use]
    pub const fn with_bold(self) -> Self {
        Self {
            bits: self.bits | Self::BOLD,
        }
    }

    /// Return a copy with italic enabled.
    #[must_use]
    pub const fn with_italic(self) -> Self {
        Self {
            bits: self.bits | Self::ITALIC,
        }
    }

    /// Return a copy with strikethrough enabled.
    #[must_use]
    pub const fn with_strikethrough(self) -> Self {
        Self {
            bits: self.bits | Self::STRIKETHROUGH,
        }
    }

    /// Return a copy with inline code enabled.
    #[must_use]
    pub const fn with_code(self) -> Self {
        Self {
            bits: self.bits | Self::CODE,
        }
    }
}

/// A styled inline text segment inside a heading, paragraph, list item, or table cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineSpan {
    /// Raw UTF-8 text content of this span.
    pub text: String,
    /// Active formatting modifiers.
    pub style: InlineStyle,
    /// Optional link destination URL when inside a Markdown link.
    pub link_url: Option<String>,
}

/// Column text alignment parsed from a GFM table delimiter row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TableAlignment {
    /// Unspecified default alignment.
    #[default]
    None,
    /// Left-aligned column.
    Left,
    /// Center-aligned column.
    Center,
    /// Right-aligned column.
    Right,
}

impl From<CmarkAlignment> for TableAlignment {
    fn from(value: CmarkAlignment) -> Self {
        match value {
            CmarkAlignment::None => Self::None,
            CmarkAlignment::Left => Self::Left,
            CmarkAlignment::Center => Self::Center,
            CmarkAlignment::Right => Self::Right,
        }
    }
}

/// A single list item supporting optional GFM task-list checkboxes and nested blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownListItem {
    /// `Some(true)` for `[x]`, `Some(false)` for `[ ]`, or `None` for regular items.
    pub task_checked: Option<bool>,
    /// Block children inside this list item (paragraphs, nested lists, code blocks, etc.).
    pub blocks: Vec<MarkdownBlock>,
}

/// Structured block-level Markdown element stored in [`ParsedMarkdown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    /// Section heading (`level` in `1..=6`).
    Heading {
        /// Heading level (`1` = `H1` through `6` = `H6`).
        level: u8,
        /// Inline spans comprising the heading text.
        spans: Vec<InlineSpan>,
    },
    /// Standard prose paragraph.
    Paragraph(Vec<InlineSpan>),
    /// Fenced or indented code block with raw text and cached syntax highlights.
    CodeBlock {
        /// Normalized language tag for display in the code header (empty if untagged).
        lang: String,
        /// Original unmodified source code preserved for 1-click clipboard copy.
        code: String,
        /// Pre-highlighted code lines for the active theme polarity.
        highlighted: Vec<HighlightedCodeLine>,
    },
    /// Ordered or unordered list.
    List {
        /// `true` for numbered lists, `false` for bullet lists.
        ordered: bool,
        /// Initial index for ordered lists (usually `1`).
        start: u64,
        /// Items contained in this list.
        items: Vec<MarkdownListItem>,
    },
    /// Quoted section containing nested blocks.
    BlockQuote(Vec<MarkdownBlock>),
    /// GFM table with column alignments, header cells, and body rows.
    Table {
        /// Column alignments from the table delimiter row.
        alignments: Vec<TableAlignment>,
        /// Header row cells.
        headers: Vec<Vec<InlineSpan>>,
        /// Body rows, each holding a list of cells.
        rows: Vec<Vec<Vec<InlineSpan>>>,
    },
    /// Horizontal rule (`---`, `***`).
    ThematicBreak,
}

/// Parsed and syntax-highlighted Markdown document ready for fast GPUI rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMarkdown {
    /// Top-level document blocks in source order.
    pub blocks: Vec<MarkdownBlock>,
}

#[derive(Debug)]
struct CacheEntry {
    source: String,
    parsed: Arc<ParsedMarkdown>,
    last_used: u64,
}

/// Bounded LRU cache storing parsed [`ParsedMarkdown`] documents keyed by [`MarkdownCacheKey`].
#[derive(Debug)]
pub struct MarkdownCache {
    capacity: usize,
    tick: u64,
    entries: HashMap<MarkdownCacheKey, CacheEntry>,
}

impl MarkdownCache {
    /// Create a new cache holding up to `capacity` entries (clamped to at least 1).
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            tick: 0,
            entries: HashMap::with_capacity(cap),
        }
    }

    /// Return the current number of cached documents.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return `true` if no documents are currently cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up or parse and insert `markdown` for `theme`.
    pub fn get_or_parse(&mut self, markdown: &str, theme: &MedalTheme) -> Arc<ParsedMarkdown> {
        let key = MarkdownCacheKey::new(markdown, theme.is_dark);
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;

        if let Some(entry) = self.entries.get_mut(&key)
            && entry.source == markdown
        {
            entry.last_used = now;
            return Arc::clone(&entry.parsed);
        }

        // Sample syntax-engine readiness BEFORE parsing (monotonic OnceLock) so a prewarm
        // completing mid-parse cannot poison the cache with unhighlighted code blocks.
        let syntax_ready = crate::ui::primitives::syntax::is_syntax_engine_ready();
        let parsed = Arc::new(parse_markdown(markdown, theme));
        if !cfg!(test) && !syntax_ready && parsed_blocks_contain_code(&parsed.blocks) {
            return parsed;
        }
        if self.entries.len() >= self.capacity
            && !self.entries.contains_key(&key)
            && let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| *k)
        {
            self.entries.remove(&evict_key);
        }

        self.entries.insert(
            key,
            CacheEntry {
                source: markdown.to_owned(),
                parsed: Arc::clone(&parsed),
                last_used: now,
            },
        );
        parsed
    }

    /// Remove all cached entries.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

fn parsed_blocks_contain_code(blocks: &[MarkdownBlock]) -> bool {
    blocks.iter().any(|block| match block {
        MarkdownBlock::CodeBlock { .. } => true,
        MarkdownBlock::BlockQuote(children) => parsed_blocks_contain_code(children),
        MarkdownBlock::List { items, .. } => items
            .iter()
            .any(|item| parsed_blocks_contain_code(&item.blocks)),
        _ => false,
    })
}

fn global_cache() -> &'static Mutex<MarkdownCache> {
    MARKDOWN_CACHE.get_or_init(|| {
        Mutex::new(MarkdownCache::with_capacity(
            DEFAULT_MARKDOWN_CACHE_CAPACITY,
        ))
    })
}

/// Parse `markdown` through the global bounded LRU cache keyed by [`MarkdownCacheKey`].
pub fn parse_markdown_cached(markdown: &str, theme: &MedalTheme) -> Arc<ParsedMarkdown> {
    let cache = global_cache();
    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.get_or_parse(markdown, theme)
}

/// Parse `markdown` directly without consulting the cache.
pub fn parse_markdown(markdown: &str, theme: &MedalTheme) -> ParsedMarkdown {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let parser = Parser::new_ext(markdown, options);
    let mut builder = MarkdownAstBuilder::new(theme);
    for event in parser {
        builder.handle_event(event);
    }
    builder.finish()
}

#[derive(Debug)]
enum Container {
    Root(Vec<MarkdownBlock>),
    BlockQuote(Vec<MarkdownBlock>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<MarkdownListItem>,
    },
    Item {
        task_checked: Option<bool>,
        blocks: Vec<MarkdownBlock>,
        inline_buf: Vec<InlineSpan>,
    },
    Heading {
        level: u8,
        spans: Vec<InlineSpan>,
    },
    Paragraph(Vec<InlineSpan>),
    CodeBlock {
        lang: String,
        code: String,
    },
    Table {
        alignments: Vec<TableAlignment>,
        headers: Vec<Vec<InlineSpan>>,
        rows: Vec<Vec<Vec<InlineSpan>>>,
        in_head: bool,
        current_row: Vec<Vec<InlineSpan>>,
        current_cell: Option<Vec<InlineSpan>>,
    },
}

struct MarkdownAstBuilder<'a> {
    theme: &'a MedalTheme,
    stack: Vec<Container>,
    style_stack: Vec<InlineStyle>,
    link_stack: Vec<String>,
    image_stack: Vec<(String, String)>,
}

impl<'a> MarkdownAstBuilder<'a> {
    fn new(theme: &'a MedalTheme) -> Self {
        Self {
            theme,
            stack: vec![Container::Root(Vec::new())],
            style_stack: vec![InlineStyle::default()],
            link_stack: Vec::new(),
            image_stack: Vec::new(),
        }
    }

    fn current_style(&self) -> InlineStyle {
        self.style_stack.last().copied().unwrap_or_default()
    }

    fn active_link(&self) -> Option<String> {
        self.link_stack.last().cloned()
    }

    fn flush_item_inline(&mut self) {
        if let Some(Container::Item {
            blocks, inline_buf, ..
        }) = self.stack.last_mut()
            && !inline_buf.is_empty()
        {
            let spans = std::mem::take(inline_buf);
            blocks.push(MarkdownBlock::Paragraph(spans));
        }
    }

    fn push_block(&mut self, block: MarkdownBlock) {
        self.flush_item_inline();
        match self.stack.last_mut() {
            Some(
                Container::Root(blocks)
                | Container::BlockQuote(blocks)
                | Container::Item { blocks, .. },
            ) => blocks.push(block),
            _ => {
                if let Some(Container::Root(blocks)) = self.stack.first_mut() {
                    blocks.push(block);
                }
            }
        }
    }

    fn push_inline_span(&mut self, text: &str, style: InlineStyle, link_url: Option<String>) {
        if text.is_empty() {
            return;
        }
        let target: Option<&mut Vec<InlineSpan>> = match self.stack.last_mut() {
            Some(
                Container::Heading { spans, .. }
                | Container::Paragraph(spans)
                | Container::Item {
                    inline_buf: spans, ..
                },
            ) => Some(spans),
            Some(Container::Table {
                current_cell: Some(cell),
                ..
            }) => Some(cell),
            _ => None,
        };

        if let Some(spans) = target {
            if let Some(last) = spans.last_mut()
                && last.style == style
                && last.link_url == link_url
                && !style.is_code()
            {
                last.text.push_str(text);
                return;
            }
            spans.push(InlineSpan {
                text: text.to_owned(),
                style,
                link_url,
            });
        } else {
            self.push_block(MarkdownBlock::Paragraph(vec![InlineSpan {
                text: text.to_owned(),
                style,
                link_url,
            }]));
        }
    }

    fn handle_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.on_start(tag),
            Event::End(tag_end) => self.on_end(tag_end),
            Event::Text(text) => self.on_text(&text),
            Event::Code(code) => self.on_code(&code),
            Event::TaskListMarker(checked) => {
                for container in self.stack.iter_mut().rev() {
                    if let Container::Item { task_checked, .. } = container {
                        *task_checked = Some(checked);
                        break;
                    }
                }
            }
            Event::SoftBreak => {
                if let Some(Container::CodeBlock { code, .. }) = self.stack.last_mut() {
                    code.push('\n');
                } else {
                    self.push_inline_span(" ", self.current_style(), self.active_link());
                }
            }
            Event::HardBreak => {
                if let Some(Container::CodeBlock { code, .. }) = self.stack.last_mut() {
                    code.push('\n');
                } else {
                    self.push_inline_span("\n", self.current_style(), self.active_link());
                }
            }
            Event::Rule => self.push_block(MarkdownBlock::ThematicBreak),
            Event::Html(html) | Event::InlineHtml(html) => {
                if let Some(Container::CodeBlock { code, .. }) = self.stack.last_mut() {
                    code.push_str(&html);
                } else {
                    self.push_inline_span(&html, self.current_style(), self.active_link());
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn on_start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush_item_inline();
                self.stack.push(Container::Heading {
                    level: heading_level_u8(level),
                    spans: Vec::new(),
                });
            }
            Tag::Paragraph => {
                self.flush_item_inline();
                self.stack.push(Container::Paragraph(Vec::new()));
            }
            Tag::BlockQuote(kind) => {
                self.flush_item_inline();
                let mut blocks = Vec::new();
                if let Some(alert) = kind {
                    let label = match alert {
                        pulldown_cmark::BlockQuoteKind::Note => "Note",
                        pulldown_cmark::BlockQuoteKind::Tip => "Tip",
                        pulldown_cmark::BlockQuoteKind::Important => "Important",
                        pulldown_cmark::BlockQuoteKind::Warning => "Warning",
                        pulldown_cmark::BlockQuoteKind::Caution => "Caution",
                    };
                    blocks.push(MarkdownBlock::Paragraph(vec![InlineSpan {
                        text: label.to_owned(),
                        style: InlineStyle::default().with_bold(),
                        link_url: None,
                    }]));
                }
                self.stack.push(Container::BlockQuote(blocks));
            }
            Tag::CodeBlock(kind) => {
                self.flush_item_inline();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.stack.push(Container::CodeBlock {
                    lang,
                    code: String::new(),
                });
            }
            Tag::List(start) => {
                self.flush_item_inline();
                self.stack.push(Container::List {
                    ordered: start.is_some(),
                    start: start.unwrap_or(1),
                    items: Vec::new(),
                });
            }
            Tag::Item => {
                self.stack.push(Container::Item {
                    task_checked: None,
                    blocks: Vec::new(),
                    inline_buf: Vec::new(),
                });
            }
            Tag::Table(alignments) => {
                self.flush_item_inline();
                self.stack.push(Container::Table {
                    alignments: alignments.into_iter().map(TableAlignment::from).collect(),
                    headers: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                    current_row: Vec::new(),
                    current_cell: None,
                });
            }
            Tag::TableHead => {
                if let Some(Container::Table {
                    in_head,
                    current_row,
                    ..
                }) = self.stack.last_mut()
                {
                    *in_head = true;
                    current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(Container::Table {
                    in_head,
                    current_row,
                    ..
                }) = self.stack.last_mut()
                {
                    *in_head = false;
                    current_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(Container::Table { current_cell, .. }) = self.stack.last_mut() {
                    *current_cell = Some(Vec::new());
                }
            }
            Tag::Strong => self.style_stack.push(self.current_style().with_bold()),
            Tag::Emphasis => self.style_stack.push(self.current_style().with_italic()),
            Tag::Strikethrough => self
                .style_stack
                .push(self.current_style().with_strikethrough()),
            Tag::Link { dest_url, .. } => self.link_stack.push(dest_url.into_string()),
            Tag::Image { dest_url, .. } => {
                self.image_stack
                    .push((dest_url.into_string(), String::new()));
            }
            _ => {}
        }
    }

    fn on_end_table_tag(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::TableCell => {
                if let Some(Container::Table {
                    current_row,
                    current_cell,
                    ..
                }) = self.stack.last_mut()
                    && let Some(cell) = current_cell.take()
                {
                    current_row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(Container::Table {
                    headers,
                    in_head,
                    current_row,
                    ..
                }) = self.stack.last_mut()
                {
                    *headers = std::mem::take(current_row);
                    *in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(Container::Table {
                    headers,
                    rows,
                    in_head,
                    current_row,
                    ..
                }) = self.stack.last_mut()
                {
                    let row = std::mem::take(current_row);
                    if *in_head {
                        *headers = row;
                    } else {
                        rows.push(row);
                    }
                }
            }
            TagEnd::Table => {
                if let Some(Container::Table {
                    alignments,
                    headers,
                    rows,
                    ..
                }) = self.stack.pop()
                {
                    self.push_block(MarkdownBlock::Table {
                        alignments,
                        headers,
                        rows,
                    });
                }
            }
            _ => {}
        }
    }

    fn on_end(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::Heading(_) => {
                if let Some(Container::Heading { level, spans }) = self.stack.pop() {
                    self.push_block(MarkdownBlock::Heading { level, spans });
                }
            }
            TagEnd::Paragraph => {
                if let Some(Container::Paragraph(spans)) = self.stack.pop() {
                    self.push_block(MarkdownBlock::Paragraph(spans));
                }
            }
            TagEnd::BlockQuote(_) => {
                if let Some(Container::BlockQuote(blocks)) = self.stack.pop() {
                    self.push_block(MarkdownBlock::BlockQuote(blocks));
                }
            }
            TagEnd::CodeBlock => {
                if let Some(Container::CodeBlock { lang, code }) = self.stack.pop() {
                    let highlighted = syntax::highlight_code_to_runs_cached(
                        &code,
                        &lang,
                        self.theme.is_dark,
                        self.theme,
                    );
                    self.push_block(MarkdownBlock::CodeBlock {
                        lang,
                        code,
                        highlighted,
                    });
                }
            }
            TagEnd::Item => {
                self.flush_item_inline();
                if let Some(Container::Item {
                    task_checked,
                    blocks,
                    ..
                }) = self.stack.pop()
                    && let Some(Container::List { items, .. }) = self.stack.last_mut()
                {
                    items.push(MarkdownListItem {
                        task_checked,
                        blocks,
                    });
                }
            }
            TagEnd::List(_) => {
                if let Some(Container::List {
                    ordered,
                    start,
                    items,
                }) = self.stack.pop()
                {
                    self.push_block(MarkdownBlock::List {
                        ordered,
                        start,
                        items,
                    });
                }
            }
            TagEnd::TableCell | TagEnd::TableHead | TagEnd::TableRow | TagEnd::Table => {
                self.on_end_table_tag(tag_end);
            }
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough
                if self.style_stack.len() > 1 =>
            {
                self.style_stack.pop();
            }
            TagEnd::Link => {
                self.link_stack.pop();
            }
            TagEnd::Image => {
                if let Some((url, alt)) = self.image_stack.pop() {
                    let trimmed = alt.trim();
                    let label = if trimmed.is_empty() {
                        "[image]".to_owned()
                    } else {
                        format!("[image: {trimmed}]")
                    };
                    let link = self
                        .active_link()
                        .or_else(|| (!url.trim().is_empty()).then_some(url));
                    self.push_inline_span(&label, self.current_style(), link);
                }
            }
            _ => {}
        }
    }

    fn on_text(&mut self, text: &str) {
        if let Some(Container::CodeBlock { code, .. }) = self.stack.last_mut() {
            code.push_str(text);
            return;
        }
        if let Some((_, alt)) = self.image_stack.last_mut() {
            alt.push_str(text);
            return;
        }
        self.push_inline_span(text, self.current_style(), self.active_link());
    }

    fn on_code(&mut self, code: &str) {
        if let Some((_, alt)) = self.image_stack.last_mut() {
            alt.push_str(code);
            return;
        }
        self.push_inline_span(code, self.current_style().with_code(), self.active_link());
    }

    fn finish(mut self) -> ParsedMarkdown {
        while self.stack.len() > 1 {
            let Some(top) = self.stack.pop() else {
                break;
            };
            match top {
                Container::Heading { level, spans } => {
                    self.push_block(MarkdownBlock::Heading { level, spans });
                }
                Container::Paragraph(spans) => {
                    self.push_block(MarkdownBlock::Paragraph(spans));
                }
                Container::BlockQuote(blocks) => {
                    self.push_block(MarkdownBlock::BlockQuote(blocks));
                }
                Container::CodeBlock { lang, code } => {
                    let highlighted = syntax::highlight_code_to_runs(
                        &code,
                        &lang,
                        self.theme.is_dark,
                        self.theme,
                    );
                    self.push_block(MarkdownBlock::CodeBlock {
                        lang,
                        code,
                        highlighted,
                    });
                }
                Container::Item {
                    task_checked,
                    mut blocks,
                    inline_buf,
                } => {
                    if !inline_buf.is_empty() {
                        blocks.push(MarkdownBlock::Paragraph(inline_buf));
                    }
                    if let Some(Container::List { items, .. }) = self.stack.last_mut() {
                        items.push(MarkdownListItem {
                            task_checked,
                            blocks,
                        });
                    }
                }
                Container::List {
                    ordered,
                    start,
                    items,
                } => {
                    self.push_block(MarkdownBlock::List {
                        ordered,
                        start,
                        items,
                    });
                }
                Container::Table {
                    alignments,
                    headers,
                    rows,
                    ..
                } => {
                    self.push_block(MarkdownBlock::Table {
                        alignments,
                        headers,
                        rows,
                    });
                }
                Container::Root(_) => {}
            }
        }

        let blocks = match self.stack.pop() {
            Some(Container::Root(blocks)) => blocks,
            _ => Vec::new(),
        };
        ParsedMarkdown { blocks }
    }
}

const fn heading_level_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

#[derive(Debug)]
struct BuiltInlineText {
    text: String,
    runs: Vec<TextRun>,
    link_ranges: Vec<Range<usize>>,
    link_urls: Vec<String>,
}

fn build_inline_runs(
    spans: &[InlineSpan],
    base_weight: FontWeight,
    base_color: Hsla,
    theme: &MedalTheme,
) -> BuiltInlineText {
    let ui_font = font(MedalTheme::ui_font());
    let mono_font = font(MedalTheme::mono_font());

    let mut text = String::new();
    let mut runs = Vec::with_capacity(spans.len());
    let mut link_ranges = Vec::new();
    let mut link_urls = Vec::new();

    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let start = text.len();
        let segment = if span.style.is_code() {
            format!(" {} ", span.text)
        } else {
            span.text.clone()
        };
        let byte_len = segment.len();
        text.push_str(&segment);
        let end = text.len();

        let mut run_font: Font = if span.style.is_code() {
            mono_font.clone()
        } else {
            ui_font.clone()
        };
        run_font.weight = if span.style.is_bold() {
            FontWeight::BOLD
        } else {
            base_weight
        };
        if span.style.is_italic() {
            run_font.style = FontStyle::Italic;
        }

        let is_link = span.link_url.as_deref().is_some_and(is_allowed_link_url);
        let color = if is_link {
            theme.info
        } else if span.style.is_code() {
            theme.text_primary
        } else if span.style.is_strikethrough() {
            theme.text_muted
        } else {
            base_color
        };

        let background_color = span.style.is_code().then_some(theme.bg_surface_hover);
        let underline = is_link.then_some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(theme.info),
            wavy: false,
        });
        let strikethrough = span.style.is_strikethrough().then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: Some(theme.text_muted),
        });

        runs.push(TextRun {
            len: byte_len,
            font: run_font,
            color,
            background_color,
            underline,
            strikethrough,
        });

        if let Some(url) = &span.link_url
            && is_allowed_link_url(url)
        {
            link_ranges.push(start..end);
            link_urls.push(url.clone());
        }
    }

    BuiltInlineText {
        text,
        runs,
        link_ranges,
        link_urls,
    }
}

fn is_allowed_link_url(url: &str) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

fn child_element_id(parent: &ElementId, suffix: impl Into<SharedString>) -> ElementId {
    ElementId::NamedChild(Box::new(parent.clone()), suffix.into())
}

fn render_inline_spans(
    id: ElementId,
    spans: &[InlineSpan],
    base_weight: FontWeight,
    base_color: Hsla,
    theme: &MedalTheme,
) -> AnyElement {
    let built = build_inline_runs(spans, base_weight, base_color, theme);
    if built.text.is_empty() {
        return div().into_any_element();
    }
    let styled = StyledText::new(SharedString::from(built.text)).with_runs(built.runs);
    if built.link_ranges.is_empty() {
        return styled.into_any_element();
    }
    let urls = built.link_urls;
    InteractiveText::new(id, styled)
        .on_click(built.link_ranges, move |range_ix, _window, cx| {
            if let Some(url) = urls.get(range_ix)
                && is_allowed_link_url(url)
            {
                cx.open_url(url.trim());
            }
        })
        .into_any_element()
}

/// Compact 1-click button that writes `text_to_copy` directly to the macOS clipboard.
pub fn copy_text_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    text_to_copy: impl Into<String>,
    theme: &MedalTheme,
) -> Stateful<Div> {
    let payload = text_to_copy.into();
    let hover_bg = theme.bg_surface_hover;
    let hover_text = theme.text_primary;
    let active_bg = theme.bg_surface_active;

    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .px(px(8.0))
        .py(px(2.0))
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.text_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_text))
        .active(move |s| s.bg(active_bg))
        .on_click(move |_event, _window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(payload.clone()));
        })
        .child(label.into())
}

/// Render plain multi-line text using GPUI [`StyledText`] with crisp typography and CJK-safe
/// line preservation (ideal for user messages, thinking blocks, and raw tool output).
pub fn render_selectable_plain_text(
    id: impl Into<ElementId>,
    text: &str,
    monospace: bool,
    theme: &MedalTheme,
) -> AnyElement {
    let base_font = if monospace {
        font(MedalTheme::mono_font())
    } else {
        font(MedalTheme::ui_font())
    };
    let text_size = if monospace {
        MedalTheme::text_mono()
    } else {
        MedalTheme::text_md()
    };
    let line_height_ratio = if monospace { 1.45 } else { 1.55 };

    let mut container = div()
        .id(id)
        .w_full()
        .flex()
        .flex_col()
        .font_family(base_font.family.clone())
        .text_size(text_size)
        .line_height(relative(line_height_ratio))
        .text_color(theme.text_primary);

    if text.is_empty() {
        return container.into_any_element();
    }

    for line in text.split('\n') {
        let clean = line.strip_suffix('\r').unwrap_or(line);
        let display = if clean.is_empty() {
            " ".to_owned()
        } else if clean.contains('\t') {
            clean.replace('\t', "    ")
        } else {
            clean.to_owned()
        };
        let run = TextRun {
            len: display.len(),
            font: base_font.clone(),
            color: theme.text_primary,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        container = container.child(
            div()
                .w_full()
                .child(StyledText::new(SharedString::from(display)).with_runs(vec![run])),
        );
    }

    container.into_any_element()
}

/// Render actively streaming Markdown without inserting transient prefixes into the global
/// document LRU cache (preventing streaming tokens from evicting committed historical messages).
pub fn render_streaming_markdown_blocks(
    id: impl Into<ElementId>,
    markdown: &str,
    theme: &MedalTheme,
) -> AnyElement {
    let root_id: ElementId = id.into();
    let parsed = parse_markdown(markdown, theme);
    render_parsed_markdown_root(&root_id, &parsed, theme, None)
}

/// Render cached Markdown blocks into bare-GPUI elements with built-in 1-click clipboard copy on
/// fenced code blocks.
pub fn render_markdown_blocks(
    id: impl Into<ElementId>,
    markdown: &str,
    theme: &MedalTheme,
) -> AnyElement {
    render_markdown_blocks_with_copy(id, markdown, theme, None)
}

/// Render cached Markdown blocks with an optional custom callback invoked alongside clipboard copy
/// whenever a code block's `Copy` button is clicked.
pub fn render_markdown_blocks_with_copy(
    id: impl Into<ElementId>,
    markdown: &str,
    theme: &MedalTheme,
    on_copy_code: Option<&CopyCodeHandler>,
) -> AnyElement {
    let root_id: ElementId = id.into();
    let parsed = parse_markdown_cached(markdown, theme);
    render_parsed_markdown_root(&root_id, &parsed, theme, on_copy_code)
}

fn render_parsed_markdown_root(
    root_id: &ElementId,
    parsed: &ParsedMarkdown,
    theme: &MedalTheme,
    on_copy_code: Option<&CopyCodeHandler>,
) -> AnyElement {
    let mut root = div()
        .id(root_id.clone())
        .w_full()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .font_family(MedalTheme::ui_font())
        .text_size(MedalTheme::text_md())
        .text_color(theme.text_primary);

    for (idx, block) in parsed.blocks.iter().enumerate() {
        let block_id = child_element_id(root_id, format!("blk-{idx}"));
        root = root.child(render_block(&block_id, block, 0, theme, on_copy_code));
    }

    root.into_any_element()
}

fn render_block(
    block_id: &ElementId,
    block: &MarkdownBlock,
    list_depth: usize,
    theme: &MedalTheme,
    on_copy_code: Option<&CopyCodeHandler>,
) -> AnyElement {
    match block {
        MarkdownBlock::Heading { level, spans } => {
            render_heading(block_id.clone(), *level, spans, theme)
        }
        MarkdownBlock::Paragraph(spans) => div()
            .w_full()
            .text_size(MedalTheme::text_md())
            .line_height(relative(1.55))
            .text_color(theme.text_primary)
            .child(render_inline_spans(
                block_id.clone(),
                spans,
                FontWeight::NORMAL,
                theme.text_primary,
                theme,
            ))
            .into_any_element(),
        MarkdownBlock::CodeBlock {
            lang,
            code,
            highlighted,
        } => render_code_block(block_id, lang, code, highlighted, theme, on_copy_code),
        MarkdownBlock::List {
            ordered,
            start,
            items,
        } => render_list(
            block_id,
            *ordered,
            *start,
            items,
            list_depth,
            theme,
            on_copy_code,
        ),
        MarkdownBlock::BlockQuote(blocks) => {
            render_blockquote(block_id, blocks, list_depth, theme, on_copy_code)
        }
        MarkdownBlock::Table {
            alignments,
            headers,
            rows,
        } => render_table(block_id, alignments, headers, rows, theme),
        MarkdownBlock::ThematicBreak => div()
            .w_full()
            .py(MedalTheme::space_2())
            .child(chrome::divider(theme))
            .into_any_element(),
    }
}

fn render_heading(
    block_id: ElementId,
    level: u8,
    spans: &[InlineSpan],
    theme: &MedalTheme,
) -> AnyElement {
    let (size, weight, color, top_pad) = match level {
        1 => (px(20.0), FontWeight::BOLD, theme.text_primary, px(6.0)),
        2 => (px(17.0), FontWeight::BOLD, theme.text_primary, px(6.0)),
        3 => (
            MedalTheme::text_lg(),
            FontWeight::SEMIBOLD,
            theme.text_primary,
            px(4.0),
        ),
        4 => (
            MedalTheme::text_md(),
            FontWeight::SEMIBOLD,
            theme.text_primary,
            px(2.0),
        ),
        5 => (
            px(12.5),
            FontWeight::SEMIBOLD,
            theme.text_secondary,
            px(2.0),
        ),
        _ => (
            MedalTheme::text_sm(),
            FontWeight::MEDIUM,
            theme.text_muted,
            px(2.0),
        ),
    };

    let mut heading = div()
        .w_full()
        .pt(top_pad)
        .text_size(size)
        .line_height(relative(1.35))
        .font_weight(weight)
        .text_color(color)
        .child(render_inline_spans(block_id, spans, weight, color, theme));

    if level == 1 {
        heading = heading
            .pb(px(4.0))
            .border_b_1()
            .border_color(theme.border_subtle);
    }

    heading.into_any_element()
}

fn render_code_block_header(
    block_id: &ElementId,
    lang: &str,
    line_count: usize,
    code: &str,
    theme: &MedalTheme,
    on_copy_code: Option<&CopyCodeHandler>,
) -> Div {
    let badge_label = if lang.trim().is_empty() {
        "code".to_owned()
    } else {
        lang.trim().to_owned()
    };
    let line_meta = if line_count == 1 {
        "1 line".to_owned()
    } else {
        format!("{line_count} lines")
    };

    let copy_id = child_element_id(block_id, "copy");
    let copy_payload = code.to_owned();
    let copy_cb = on_copy_code.cloned();
    let hover_bg = theme.bg_surface_hover;
    let hover_text = theme.text_primary;
    let active_bg = theme.bg_surface_active;

    let copy_btn = div()
        .id(copy_id)
        .flex()
        .items_center()
        .justify_center()
        .px(px(8.0))
        .py(px(2.0))
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.text_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_text))
        .active(move |s| s.bg(active_bg))
        .on_click(move |_event, window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(copy_payload.clone()));
            if let Some(callback) = &copy_cb {
                callback(&copy_payload, window, cx);
            }
        })
        .child("Copy");

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .px(MedalTheme::space_3())
        .py(px(6.0))
        .bg(theme.bg_sidebar)
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .flex()
                .items_center()
                .gap(MedalTheme::space_2())
                .child(
                    div()
                        .font_family(MedalTheme::mono_font())
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(badge_label)),
                )
                .child(
                    div()
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_muted)
                        .child(SharedString::from(line_meta)),
                ),
        )
        .child(copy_btn)
}

fn render_code_block(
    block_id: &ElementId,
    lang: &str,
    code: &str,
    highlighted: &[HighlightedCodeLine],
    theme: &MedalTheme,
    on_copy_code: Option<&CopyCodeHandler>,
) -> AnyElement {
    let header = render_code_block_header(
        block_id,
        lang,
        highlighted.len().max(1),
        code,
        theme,
        on_copy_code,
    );

    let mono_font = font(MedalTheme::mono_font());
    let show_line_numbers = highlighted.len() > 1;
    let gutter_digits = highlighted.len().max(1).to_string().len().max(2);

    let scroll_id = child_element_id(block_id, "scroll");
    let mut body = div()
        .id(scroll_id)
        .w_full()
        .overflow_x_scroll()
        .p(MedalTheme::space_3())
        .flex()
        .flex_col()
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_mono())
        .line_height(relative(1.45))
        .text_color(theme.text_primary);

    if highlighted.is_empty() {
        body = body.child(div().child(" "));
    } else {
        for (idx, line) in highlighted.iter().enumerate() {
            let content_el: AnyElement = if line.text.is_empty() {
                div().child(" ").into_any_element()
            } else {
                let runs = line.to_text_runs(&mono_font, theme.text_primary);
                StyledText::new(SharedString::from(line.text.clone()))
                    .with_runs(runs)
                    .into_any_element()
            };

            let mut row = div().flex().flex_row().items_start().w_full();
            if show_line_numbers {
                let line_no = idx.saturating_add(1);
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .pr(MedalTheme::space_3())
                        .text_color(theme.text_muted)
                        .child(SharedString::from(format!("{line_no:>gutter_digits$}"))),
                );
            }
            row = row.child(div().flex_shrink_0().whitespace_nowrap().child(content_el));
            body = body.child(row);
        }
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_code)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
}

fn render_list(
    block_id: &ElementId,
    ordered: bool,
    start: u64,
    items: &[MarkdownListItem],
    list_depth: usize,
    theme: &MedalTheme,
    on_copy_code: Option<&CopyCodeHandler>,
) -> AnyElement {
    let mut list_col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .pl(MedalTheme::space_2());

    for (idx, item) in items.iter().enumerate() {
        let (marker_text, marker_color) = match item.task_checked {
            Some(true) => ("☑".to_owned(), theme.success),
            Some(false) => ("☐".to_owned(), theme.text_muted),
            None if ordered => {
                let num = start.saturating_add(u64::try_from(idx).unwrap_or(u64::MAX));
                (format!("{num}."), theme.text_muted)
            }
            None => {
                let bullet = match list_depth {
                    0 => "•",
                    1 => "◦",
                    _ => "▪",
                };
                (bullet.to_owned(), theme.accent)
            }
        };

        let mut content = div().flex_1().min_w_0().flex().flex_col().gap(px(4.0));

        for (child_idx, child_block) in item.blocks.iter().enumerate() {
            let child_id = child_element_id(block_id, format!("li-{idx}-{child_idx}"));
            content = content.child(render_block(
                &child_id,
                child_block,
                list_depth.saturating_add(1),
                theme,
                on_copy_code,
            ));
        }

        let row = div()
            .w_full()
            .flex()
            .flex_row()
            .items_start()
            .gap(MedalTheme::space_2())
            .child(
                div()
                    .flex_shrink_0()
                    .min_w(px(16.0))
                    .text_size(MedalTheme::text_md())
                    .line_height(relative(1.55))
                    .text_color(marker_color)
                    .child(SharedString::from(marker_text)),
            )
            .child(content);

        list_col = list_col.child(row);
    }

    list_col.into_any_element()
}

fn render_blockquote(
    block_id: &ElementId,
    blocks: &[MarkdownBlock],
    list_depth: usize,
    theme: &MedalTheme,
    on_copy_code: Option<&CopyCodeHandler>,
) -> AnyElement {
    let mut inner = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .text_color(theme.text_secondary);

    for (idx, child) in blocks.iter().enumerate() {
        let child_id = child_element_id(block_id, format!("bq-{idx}"));
        inner = inner.child(render_block(
            &child_id,
            child,
            list_depth,
            theme,
            on_copy_code,
        ));
    }

    div()
        .w_full()
        .flex()
        .flex_row()
        .gap(MedalTheme::space_3())
        .px(MedalTheme::space_3())
        .py(MedalTheme::space_2())
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_sidebar.opacity(0.65))
        .child(
            div()
                .w(px(3.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(theme.accent),
        )
        .child(inner)
        .into_any_element()
}

fn render_table(
    block_id: &ElementId,
    alignments: &[TableAlignment],
    headers: &[Vec<InlineSpan>],
    rows: &[Vec<Vec<InlineSpan>>],
    theme: &MedalTheme,
) -> AnyElement {
    let col_count = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if col_count == 0 {
        return div().into_any_element();
    }

    let mut table = div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_md())
        .border_1()
        .border_color(theme.border)
        .overflow_hidden();

    if !headers.is_empty() {
        let mut header_row = div()
            .w_full()
            .flex()
            .flex_row()
            .bg(theme.bg_sidebar)
            .border_b_1()
            .border_color(theme.border);

        for col_idx in 0..col_count {
            let cell_spans = headers.get(col_idx).map_or(&[][..], Vec::as_slice);
            let align = alignments.get(col_idx).copied().unwrap_or_default();
            let cell_id = child_element_id(block_id, format!("th-{col_idx}"));
            let mut cell = aligned_cell(align)
                .flex_1()
                .min_w_0()
                .px(MedalTheme::space_2())
                .py(px(6.0))
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .child(render_inline_spans(
                    cell_id,
                    cell_spans,
                    FontWeight::SEMIBOLD,
                    theme.text_primary,
                    theme,
                ));
            if col_idx + 1 < col_count {
                cell = cell.border_r_1().border_color(theme.border_subtle);
            }
            header_row = header_row.child(cell);
        }

        table = table.child(header_row);
    }

    for (row_idx, row) in rows.iter().enumerate() {
        let row_bg = if row_idx % 2 == 1 {
            theme.bg_sidebar.opacity(0.35)
        } else {
            theme.bg_canvas
        };
        let mut row_el = div().w_full().flex().flex_row().bg(row_bg);
        if row_idx + 1 < rows.len() {
            row_el = row_el.border_b_1().border_color(theme.border_subtle);
        }

        for col_idx in 0..col_count {
            let cell_spans = row.get(col_idx).map_or(&[][..], Vec::as_slice);
            let align = alignments.get(col_idx).copied().unwrap_or_default();
            let cell_id = child_element_id(block_id, format!("td-{row_idx}-{col_idx}"));
            let mut cell = aligned_cell(align)
                .flex_1()
                .min_w_0()
                .px(MedalTheme::space_2())
                .py(px(6.0))
                .text_size(MedalTheme::text_sm())
                .line_height(relative(1.45))
                .text_color(theme.text_primary)
                .child(render_inline_spans(
                    cell_id,
                    cell_spans,
                    FontWeight::NORMAL,
                    theme.text_primary,
                    theme,
                ));
            if col_idx + 1 < col_count {
                cell = cell.border_r_1().border_color(theme.border_subtle);
            }
            row_el = row_el.child(cell);
        }

        table = table.child(row_el);
    }

    table.into_any_element()
}

fn aligned_cell(alignment: TableAlignment) -> Div {
    let base = div().flex().items_center();
    match alignment {
        TableAlignment::None | TableAlignment::Left => base.justify_start(),
        TableAlignment::Center => base.justify_center(),
        TableAlignment::Right => base.justify_end(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_paragraphs_inline_styles_and_rules() {
        let theme = MedalTheme::dark();
        let md = "\
# Heading One
## Heading Two
###### Heading Six

Hello **bold**, *italic*, ~~strike~~, `code()`, and [Medal](https://example.com).

---
";
        let parsed = parse_markdown(md, &theme);
        assert_eq!(parsed.blocks.len(), 5);

        assert!(matches!(
            &parsed.blocks[0],
            MarkdownBlock::Heading { level: 1, spans }
                if spans.len() == 1 && spans[0].text == "Heading One"
        ));
        assert!(matches!(
            &parsed.blocks[1],
            MarkdownBlock::Heading { level: 2, .. }
        ));
        assert!(matches!(
            &parsed.blocks[2],
            MarkdownBlock::Heading { level: 6, .. }
        ));

        let MarkdownBlock::Paragraph(spans) = &parsed.blocks[3] else {
            panic!("expected paragraph block");
        };
        assert!(spans.iter().any(|s| s.text == "bold" && s.style.is_bold()));
        assert!(
            spans
                .iter()
                .any(|s| s.text == "italic" && s.style.is_italic())
        );
        assert!(
            spans
                .iter()
                .any(|s| s.text == "strike" && s.style.is_strikethrough())
        );
        assert!(
            spans
                .iter()
                .any(|s| s.text == "code()" && s.style.is_code())
        );
        assert!(spans.iter().any(|s| {
            s.text == "Medal" && s.link_url.as_deref() == Some("https://example.com")
        }));

        assert_eq!(parsed.blocks[4], MarkdownBlock::ThematicBreak);
    }

    #[test]
    fn parses_fenced_code_blocks_with_syntax_highlights_and_raw_copy_payload() {
        let theme = MedalTheme::dark();
        let md = "```rust\nfn main() {\n\tprintln!(\"hi\");\n}\n```\n";
        let parsed = parse_markdown(md, &theme);
        assert_eq!(parsed.blocks.len(), 1);

        let MarkdownBlock::CodeBlock {
            lang,
            code,
            highlighted,
        } = &parsed.blocks[0]
        else {
            panic!("expected code block");
        };
        assert_eq!(lang, "rust");
        assert!(code.contains('\t'), "raw copy payload must keep tabs");
        assert_eq!(highlighted.len(), 3);
        assert_ne!(highlighted[0].highlights, Vec::new());
        assert!(highlighted[1].text.starts_with("    println!"));
    }

    #[test]
    fn parses_tables_lists_tasklists_and_blockquotes() {
        let theme = MedalTheme::light();
        let md = "\
| Name | Count | Status |
| :--- | :---: | ---: |
| `alpha` | **12** | ok |
| beta | 3 | pending |

1. First item
2. Second item
   - Nested bullet

- [x] Shipped
- [ ] Todo

> Quoted text
>
> > Deep quote
";
        let parsed = parse_markdown(md, &theme);
        assert_eq!(parsed.blocks.len(), 4);

        let MarkdownBlock::Table {
            alignments,
            headers,
            rows,
        } = &parsed.blocks[0]
        else {
            panic!("expected table");
        };
        assert_eq!(
            alignments,
            &[
                TableAlignment::Left,
                TableAlignment::Center,
                TableAlignment::Right
            ]
        );
        assert_eq!(headers.len(), 3);
        assert_eq!(rows.len(), 2);
        assert!(rows[0][0][0].style.is_code());
        assert!(rows[0][1][0].style.is_bold());

        let MarkdownBlock::List {
            ordered,
            start,
            items,
        } = &parsed.blocks[1]
        else {
            panic!("expected ordered list");
        };
        assert!(*ordered);
        assert_eq!(*start, 1);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].blocks.len(), 2);
        assert!(matches!(
            items[1].blocks[1],
            MarkdownBlock::List { ordered: false, .. }
        ));

        let MarkdownBlock::List {
            ordered: false,
            items: task_items,
            ..
        } = &parsed.blocks[2]
        else {
            panic!("expected task list");
        };
        assert_eq!(task_items[0].task_checked, Some(true));
        assert_eq!(task_items[1].task_checked, Some(false));

        let MarkdownBlock::BlockQuote(outer) = &parsed.blocks[3] else {
            panic!("expected blockquote");
        };
        assert_eq!(outer.len(), 2);
        assert!(matches!(outer[1], MarkdownBlock::BlockQuote(_)));
    }

    #[test]
    fn lru_cache_reuses_entries_separates_polarity_and_evicts_oldest() {
        let dark = MedalTheme::dark();
        let light = MedalTheme::light();
        let mut cache = MarkdownCache::with_capacity(2);

        let first = cache.get_or_parse("# One", &dark);
        let first_again = cache.get_or_parse("# One", &dark);
        assert!(Arc::ptr_eq(&first, &first_again));
        assert_eq!(cache.len(), 1);

        // Same content with light theme is a distinct cache key.
        let first_light = cache.get_or_parse("# One", &light);
        assert!(!Arc::ptr_eq(&first, &first_light));
        assert_eq!(cache.len(), 2);

        // Touch dark entry so light becomes least recently used.
        let _ = cache.get_or_parse("# One", &dark);

        // Inserting a third entry evicts light entry while keeping dark entry.
        let second = cache.get_or_parse("# Two", &dark);
        assert_eq!(cache.len(), 2);
        assert!(Arc::ptr_eq(&first, &cache.get_or_parse("# One", &dark)));
        assert!(Arc::ptr_eq(&second, &cache.get_or_parse("# Two", &dark)));

        // Re-requesting evicted light entry allocates a fresh Arc.
        let first_light_rebuilt = cache.get_or_parse("# One", &light);
        assert!(!Arc::ptr_eq(&first_light, &first_light_rebuilt));
    }

    #[test]
    fn cjk_and_emoji_inline_runs_respect_utf8_boundaries() {
        let theme = MedalTheme::dark();
        let md = "中文 **加粗🚀** 与 `代码_测试()` 以及 [链接](https://medal.dev) 和 ~~删除线~~。";
        let parsed = parse_markdown(md, &theme);
        let MarkdownBlock::Paragraph(spans) = &parsed.blocks[0] else {
            panic!("expected paragraph");
        };

        let built = build_inline_runs(spans, FontWeight::NORMAL, theme.text_primary, &theme);
        let mut cursor = 0usize;
        for run in &built.runs {
            cursor += run.len;
            assert!(built.text.is_char_boundary(cursor));
        }
        assert_eq!(cursor, built.text.len());
        assert_eq!(built.link_ranges.len(), 1);
        let range = &built.link_ranges[0];
        assert!(built.text.is_char_boundary(range.start));
        assert!(built.text.is_char_boundary(range.end));
        assert_eq!(&built.text[range.clone()], "链接");

        // Verify StyledText::with_runs accepts the built runs without panicking.
        let _styled = StyledText::new(SharedString::from(built.text)).with_runs(built.runs);
    }

    #[test]
    fn renders_markdown_and_plain_helpers_without_panicking() {
        let dark = MedalTheme::dark();
        let light = MedalTheme::light();
        let sample = "# Title\n\nParagraph with `inline` and [link](https://example.com).\n\n```ts\nconst x = 1;\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |\n";

        let _el_dark = render_markdown_blocks("md-dark", sample, &dark);
        let _el_light = render_markdown_blocks("md-light", sample, &light);
        let _copy = copy_text_button("copy-1", "Copy", "hello", &dark);
        let _plain = render_selectable_plain_text("plain-1", "line 1\n\nline 3\t中文", true, &dark);
        let _plain_empty = render_selectable_plain_text("plain-empty", "", false, &light);
    }
}
