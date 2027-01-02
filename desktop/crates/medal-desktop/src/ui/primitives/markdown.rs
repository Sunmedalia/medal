//! Cached `pulldown_cmark` + `syntect` Markdown parser and bare-GPUI block renderer.
//!
//! Parsing and syntax highlighting are memoized inside a thread-safe bounded LRU cache keyed by
//! [`MarkdownCacheKey`] so scrolling virtualized transcripts reuses pre-highlighted blocks without
//! re-parsing on every frame.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{
    AnyElement, App, BorrowAppContext as _, Bounds, ClipboardItem, CursorStyle, DispatchPhase, Div,
    Element, ElementId, EntityId, Font, FontStyle, FontWeight, Global, GlobalElementId, Hitbox,
    HitboxBehavior, Hsla, InspectorElementId, InteractiveElement as _, IntoElement, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, ParentElement as _,
    Pixels, Point, SharedString, Stateful, StatefulInteractiveElement as _, StrikethroughStyle,
    Styled as _, StyledText, Subscription, TextLayout, TextRun, UnderlineStyle, Window, WindowId,
    WrappedLineLayout, div, fill, font, point, px, relative,
};
use pulldown_cmark::{
    Alignment as CmarkAlignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};

use crate::theme::MedalTheme;
use crate::ui::primitives::MarkdownCacheKey;
use crate::ui::primitives::chrome;
use crate::ui::primitives::syntax::{self, HighlightedCodeLine, estimate_highlighted_lines_bytes};
use crate::ui::primitives::utf16;
use crate::ui::primitives::{IconName, icons};

/// Default maximum number of parsed Markdown documents retained in the process-global LRU cache.
pub const DEFAULT_MARKDOWN_CACHE_CAPACITY: usize = 256;

/// Default maximum estimated memory footprint (`8 MiB`) of the process-global Markdown LRU cache.
pub const DEFAULT_MARKDOWN_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Default maximum estimated memory footprint (`4 MiB`) of the dedicated streaming Markdown cache.
const STREAMING_MARKDOWN_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Small horizontal width painted when a selection covers a trailing newline in [`SelectableText`].
const NEWLINE_SELECTION_WIDTH: f32 = 6.0;

/// Optional callback invoked when the user clicks a fenced code block's `Copy` button.
pub type CopyCodeHandler = Arc<dyn Fn(&str, &mut Window, &mut App) + Send + Sync>;

static MARKDOWN_CACHE: OnceLock<Mutex<MarkdownCache>> = OnceLock::new();
static STREAMING_MARKDOWN_CACHE: OnceLock<Mutex<StreamingMarkdownCache>> = OnceLock::new();
static NEXT_SELECTION_OWNER: AtomicU64 = AtomicU64::new(1);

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
    /// Fenced or indented code block with raw text and shared cached syntax highlights.
    CodeBlock {
        /// Normalized language tag for display in the code header (empty if untagged).
        lang: String,
        /// Original unmodified source code preserved for 1-click clipboard copy.
        code: String,
        /// Pre-highlighted code lines shared via `Arc` for the active theme polarity.
        highlighted: Arc<[HighlightedCodeLine]>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct InternalMarkdownKey {
    base: MarkdownCacheKey,
    secondary_hash: u64,
}

impl InternalMarkdownKey {
    fn new(markdown: &str, is_dark: bool) -> Self {
        Self {
            base: MarkdownCacheKey::new(markdown, is_dark),
            secondary_hash: secondary_digest_64(markdown.as_bytes()),
        }
    }
}

fn secondary_digest_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0x9e37_79b9_7f4a_7c15;
    for &byte in bytes {
        h = h.rotate_left(7) ^ u64::from(byte);
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h
}

/// Estimate the heap + struct byte footprint of a [`ParsedMarkdown`] document for bounded cache
/// accounting.
pub fn estimate_parsed_markdown_bytes(parsed: &ParsedMarkdown) -> usize {
    std::mem::size_of::<ParsedMarkdown>().saturating_add(estimate_blocks_bytes(&parsed.blocks))
}

fn estimate_blocks_bytes(blocks: &[MarkdownBlock]) -> usize {
    let mut total = blocks
        .len()
        .saturating_mul(std::mem::size_of::<MarkdownBlock>());
    for block in blocks {
        match block {
            MarkdownBlock::Heading { spans, .. } | MarkdownBlock::Paragraph(spans) => {
                total = total.saturating_add(estimate_spans_bytes(spans));
            }
            MarkdownBlock::CodeBlock {
                lang,
                code,
                highlighted,
            } => {
                total = total
                    .saturating_add(lang.capacity())
                    .saturating_add(code.capacity())
                    .saturating_add(estimate_highlighted_lines_bytes(highlighted));
            }
            MarkdownBlock::List { items, .. } => {
                total = total.saturating_add(
                    items
                        .capacity()
                        .saturating_mul(std::mem::size_of::<MarkdownListItem>()),
                );
                for item in items {
                    total = total.saturating_add(estimate_blocks_bytes(&item.blocks));
                }
            }
            MarkdownBlock::BlockQuote(children) => {
                total = total.saturating_add(estimate_blocks_bytes(children));
            }
            MarkdownBlock::Table {
                alignments,
                headers,
                rows,
            } => {
                total = total.saturating_add(
                    alignments
                        .capacity()
                        .saturating_mul(std::mem::size_of::<TableAlignment>()),
                );
                for cell in headers {
                    total = total.saturating_add(estimate_spans_bytes(cell));
                }
                for row in rows {
                    for cell in row {
                        total = total.saturating_add(estimate_spans_bytes(cell));
                    }
                }
            }
            MarkdownBlock::ThematicBreak => {}
        }
    }
    total
}

fn estimate_spans_bytes(spans: &[InlineSpan]) -> usize {
    let base = spans
        .len()
        .saturating_mul(std::mem::size_of::<InlineSpan>());
    let heap: usize = spans
        .iter()
        .map(|span| {
            span.text
                .capacity()
                .saturating_add(span.link_url.as_ref().map_or(0, String::capacity))
        })
        .sum();
    base.saturating_add(heap)
}

#[derive(Debug)]
struct CacheEntry {
    parsed: Arc<ParsedMarkdown>,
    approx_bytes: usize,
    last_used: u64,
}

/// Bounded entry- and byte-budgeted LRU cache storing parsed [`ParsedMarkdown`] documents keyed by
/// a collision-resistant 128-bit digest + byte length + theme polarity (without duplicating raw
/// Markdown source strings in memory).
#[derive(Debug)]
pub struct MarkdownCache {
    capacity: usize,
    max_bytes: usize,
    total_bytes: usize,
    tick: u64,
    entries: HashMap<InternalMarkdownKey, CacheEntry>,
}

impl MarkdownCache {
    /// Create a new cache holding up to `capacity` entries under [`DEFAULT_MARKDOWN_CACHE_MAX_BYTES`].
    pub fn with_capacity(capacity: usize) -> Self {
        Self::with_limits(capacity, DEFAULT_MARKDOWN_CACHE_MAX_BYTES)
    }

    /// Create a new cache enforcing both `capacity` (max entries) and `max_bytes` (byte budget).
    pub fn with_limits(capacity: usize, max_bytes: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            tick: 0,
            entries: HashMap::with_capacity(cap.min(256)),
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

    /// Return the estimated retained memory footprint in bytes.
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Look up or parse and insert `markdown` for `theme`.
    pub fn get_or_parse(&mut self, markdown: &str, theme: &MedalTheme) -> Arc<ParsedMarkdown> {
        let key = InternalMarkdownKey::new(markdown, theme.is_dark);
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;

        if let Some(entry) = self.entries.get_mut(&key) {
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
        self.insert_entry(key, Arc::clone(&parsed), now);
        parsed
    }

    fn get(&mut self, key: InternalMarkdownKey) -> Option<Arc<ParsedMarkdown>> {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        let entry = self.entries.get_mut(&key)?;
        entry.last_used = now;
        Some(Arc::clone(&entry.parsed))
    }

    fn insert_entry(&mut self, key: InternalMarkdownKey, parsed: Arc<ParsedMarkdown>, now: u64) {
        let approx_bytes = estimate_parsed_markdown_bytes(&parsed);
        if approx_bytes > self.max_bytes {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.approx_bytes);
        }

        while !self.entries.is_empty()
            && (self.entries.len() >= self.capacity
                || self.total_bytes.saturating_add(approx_bytes) > self.max_bytes)
        {
            let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
            }
        }

        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.insert(
            key,
            CacheEntry {
                parsed,
                approx_bytes,
                last_used: now,
            },
        );
    }

    /// Remove all cached entries and reset byte accounting.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

/// Dedicated compact cache for actively streaming Markdown drafts so repeated frames with
/// identical streaming text reuse the parsed `Arc<ParsedMarkdown>` in O(1) without evicting
/// committed historical messages from the global [`MarkdownCache`].
#[derive(Debug)]
pub struct StreamingMarkdownCache {
    inner: MarkdownCache,
}

impl Default for StreamingMarkdownCache {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingMarkdownCache {
    /// Create a compact 2-slot streaming Markdown cache.
    pub fn new() -> Self {
        Self {
            inner: MarkdownCache::with_limits(2, STREAMING_MARKDOWN_CACHE_MAX_BYTES),
        }
    }

    /// Return the cached [`ParsedMarkdown`] for `(markdown, theme.is_dark)`, parsing only when the
    /// streaming buffer or theme polarity changed.
    pub fn get_or_parse(&mut self, markdown: &str, theme: &MedalTheme) -> Arc<ParsedMarkdown> {
        self.inner.get_or_parse(markdown, theme)
    }

    /// Clear cached streaming drafts (e.g. when a turn finishes or session switches).
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Number of currently cached streaming entries.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the streaming cache is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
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
        Mutex::new(MarkdownCache::with_limits(
            DEFAULT_MARKDOWN_CACHE_CAPACITY,
            DEFAULT_MARKDOWN_CACHE_MAX_BYTES,
        ))
    })
}

fn global_streaming_cache() -> &'static Mutex<StreamingMarkdownCache> {
    STREAMING_MARKDOWN_CACHE.get_or_init(|| Mutex::new(StreamingMarkdownCache::new()))
}

/// Parse `markdown` through the global bounded LRU cache keyed by [`MarkdownCacheKey`].
pub fn parse_markdown_cached(markdown: &str, theme: &MedalTheme) -> Arc<ParsedMarkdown> {
    let key = InternalMarkdownKey::new(markdown, theme.is_dark);
    let cache = global_cache();
    {
        let mut guard = match cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(hit) = guard.get(key) {
            return hit;
        }
    }

    // Parse outside the global mutex so background/UI threads do not block cache lookups.
    // Sample syntax-engine readiness BEFORE parsing so a prewarm completing mid-parse cannot
    // poison the cache with unhighlighted code blocks.
    let syntax_ready = crate::ui::primitives::syntax::is_syntax_engine_ready();
    let parsed = Arc::new(parse_markdown(markdown, theme));
    if !cfg!(test) && !syntax_ready && parsed_blocks_contain_code(&parsed.blocks) {
        return parsed;
    }
    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.tick = guard.tick.wrapping_add(1);
    let now = guard.tick;
    guard.insert_entry(key, Arc::clone(&parsed), now);
    parsed
}

/// Parse actively streaming `markdown` through the dedicated 2-slot streaming cache so repeated
/// frames with unchanged streaming text avoid re-parsing without evicting committed messages.
pub fn parse_streaming_markdown_cached(markdown: &str, theme: &MedalTheme) -> Arc<ParsedMarkdown> {
    let cache = global_streaming_cache();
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectionDragMode {
    Char,
    Word(Range<usize>),
    Line(Range<usize>),
}

#[derive(Debug, Clone)]
struct ActiveTextSelection {
    owner: Option<u64>,
    owner_view: Option<EntityId>,
    owner_window: Option<WindowId>,
    anchor: usize,
    head: usize,
    dragging: bool,
    drag_mode: SelectionDragMode,
    mouse_down_link_ix: Option<usize>,
    selected_text: String,
}

impl Default for ActiveTextSelection {
    fn default() -> Self {
        Self {
            owner: None,
            owner_view: None,
            owner_window: None,
            anchor: 0,
            head: 0,
            dragging: false,
            drag_mode: SelectionDragMode::Char,
            mouse_down_link_ix: None,
            selected_text: String::new(),
        }
    }
}

impl ActiveTextSelection {
    fn ordered_range(&self) -> Range<usize> {
        if self.anchor <= self.head {
            self.anchor..self.head
        } else {
            self.head..self.anchor
        }
    }

    fn clear(&mut self) {
        self.owner = None;
        self.owner_view = None;
        self.owner_window = None;
        self.anchor = 0;
        self.head = 0;
        self.dragging = false;
        self.drag_mode = SelectionDragMode::Char;
        self.mouse_down_link_ix = None;
        self.selected_text.clear();
    }
}

#[derive(Debug, Default)]
struct GlobalTextSelection(ActiveTextSelection);

impl Global for GlobalTextSelection {}

struct GlobalTextSelectionObserver {
    _subscription: Subscription,
}

impl Global for GlobalTextSelectionObserver {}

fn ensure_selection_keystroke_observer(cx: &mut App) {
    if cx.try_global::<GlobalTextSelectionObserver>().is_some() {
        return;
    }
    let subscription = cx.observe_keystrokes(|event, window, cx| {
        if event.action.is_some() {
            return;
        }
        let current_window_id = window.window_handle().window_id();
        let active = cx.try_global::<GlobalTextSelection>().and_then(|g| {
            if g.0.owner.is_some()
                && g.0.owner_window == Some(current_window_id)
                && !g.0.ordered_range().is_empty()
            {
                Some((g.0.selected_text.clone(), g.0.owner_view))
            } else {
                None
            }
        });
        let Some((selected, owner_view)) = active else {
            return;
        };
        let mods = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if mods.platform
            && !mods.control
            && !mods.alt
            && !mods.shift
            && key.eq_ignore_ascii_case("c")
        {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
            cx.stop_propagation();
        } else if !mods.platform && !mods.control && !mods.alt && !mods.shift && key == "escape" {
            cx.update_default_global::<GlobalTextSelection, _>(|g, _| g.0.clear());
            if let Some(view_id) = owner_view {
                cx.notify(view_id);
            }
            window.refresh();
            cx.stop_propagation();
        }
    });
    cx.set_global(GlobalTextSelectionObserver {
        _subscription: subscription,
    });
}

struct SelectableTextState {
    owner_id: u64,
}

impl Default for SelectableTextState {
    fn default() -> Self {
        Self {
            owner_id: NEXT_SELECTION_OWNER.fetch_add(1, Ordering::Relaxed),
        }
    }
}

/// Lightweight read-only GPUI [`Element`] supporting mouse click-drag text selection,
/// double-click word selection, triple-click line selection, clickable inline link ranges, and
/// `Cmd+C` clipboard copy without allocating a separate GPUI entity per block.
pub struct SelectableText {
    id: ElementId,
    text: SharedString,
    styled: StyledText,
    selection_bg: Hsla,
    link_ranges: Vec<Range<usize>>,
    link_urls: Vec<String>,
}

impl std::fmt::Debug for SelectableText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelectableText")
            .field("id", &self.id)
            .field("len", &self.text.len())
            .field("links", &self.link_ranges.len())
            .finish_non_exhaustive()
    }
}

impl SelectableText {
    /// Construct a [`SelectableText`] element from `text`, exhaustive [`TextRun`]s, and highlight color.
    pub fn new(
        id: impl Into<ElementId>,
        text: impl Into<SharedString>,
        runs: Vec<TextRun>,
        selection_bg: Hsla,
    ) -> Self {
        let shared: SharedString = text.into();
        let styled = StyledText::new(shared.clone()).with_runs(runs);
        Self {
            id: id.into(),
            text: shared,
            styled,
            selection_bg,
            link_ranges: Vec::new(),
            link_urls: Vec::new(),
        }
    }

    /// Attach clickable URL ranges (click opens the URL when no text drag occurred).
    #[must_use]
    pub fn with_links(mut self, link_ranges: Vec<Range<usize>>, link_urls: Vec<String>) -> Self {
        self.link_ranges = link_ranges;
        self.link_urls = link_urls;
        self
    }
}

impl IntoElement for SelectableText {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.styled.request_layout(None, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        self.styled
            .prepaint(None, inspector_id, bounds, state, window, cx);
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    #[allow(clippy::too_many_lines)]
    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(global_id) = global_id else {
            self.styled
                .paint(None, inspector_id, bounds, &mut (), &mut (), window, cx);
            return;
        };

        let owner_id =
            window.with_element_state::<SelectableTextState, _>(global_id, |state, _window| {
                let state = state.unwrap_or_default();
                let id = state.owner_id;
                (id, state)
            });

        let text_layout = self.styled.layout().clone();
        let current_view = window.current_view();

        let hovering_link = !self.link_ranges.is_empty()
            && text_layout
                .index_for_position(window.mouse_position())
                .ok()
                .is_some_and(|ix| self.link_ranges.iter().any(|r| r.contains(&ix)));
        if hovering_link {
            window.set_cursor_style(CursorStyle::PointingHand, hitbox);
        } else {
            window.set_cursor_style(CursorStyle::IBeam, hitbox);
        }

        // Paint selection background quads beneath the shaped glyphs when this block owns selection.
        if let Some(sel_range) = cx.try_global::<GlobalTextSelection>().and_then(|global| {
            if global.0.owner == Some(owner_id) {
                let range = global.0.ordered_range();
                (!range.is_empty()).then_some(range)
            } else {
                None
            }
        }) {
            let quads = compute_selectable_quads(
                &self.text,
                &text_layout,
                bounds,
                sel_range,
                self.selection_bg,
            );
            for quad in quads {
                window.paint_quad(quad);
            }
        }

        self.styled
            .paint(None, inspector_id, bounds, &mut (), &mut (), window, cx);

        // Mouse down: initiate char/word/line selection or clear selection if clicking elsewhere.
        {
            let hitbox = hitbox.clone();
            let text = self.text.clone();
            let text_layout = text_layout.clone();
            let link_ranges = self.link_ranges.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                    return;
                }
                if hitbox.is_hovered(window) {
                    let ix = closest_index_for_point(&text, &text_layout, bounds, event.position);
                    let link_ix = (!link_ranges.is_empty())
                        .then(|| {
                            text_layout
                                .index_for_position(event.position)
                                .ok()
                                .and_then(|hit| link_ranges.iter().position(|r| r.contains(&hit)))
                        })
                        .flatten();

                    let (anchor, head, drag_mode) = if event.click_count >= 3 {
                        let start = utf16::line_start_offset(&text, ix);
                        let end = utf16::line_end_offset(&text, ix);
                        (start, end, SelectionDragMode::Line(start..end))
                    } else if event.click_count == 2 {
                        let word = utf16::word_range_at(&text, ix);
                        (word.start, word.end, SelectionDragMode::Word(word))
                    } else if event.modifiers.shift {
                        let prev_anchor = cx
                            .try_global::<GlobalTextSelection>()
                            .filter(|g| g.0.owner == Some(owner_id))
                            .map_or(ix, |g| g.0.anchor);
                        (prev_anchor, ix, SelectionDragMode::Char)
                    } else {
                        (ix, ix, SelectionDragMode::Char)
                    };

                    let ordered = if anchor <= head {
                        anchor..head
                    } else {
                        head..anchor
                    };
                    let selected_text = text.get(ordered).unwrap_or("").to_owned();
                    let next_state = ActiveTextSelection {
                        owner: Some(owner_id),
                        owner_view: Some(current_view),
                        owner_window: Some(window.window_handle().window_id()),
                        anchor,
                        head,
                        dragging: true,
                        drag_mode,
                        mouse_down_link_ix: (event.click_count == 1).then_some(link_ix).flatten(),
                        selected_text,
                    };
                    ensure_selection_keystroke_observer(cx);
                    cx.set_global(GlobalTextSelection(next_state));
                    if event.click_count >= 2 || event.modifiers.shift {
                        cx.stop_propagation();
                    }
                    cx.notify(current_view);
                    window.refresh();
                } else if !event.modifiers.shift
                    && cx
                        .try_global::<GlobalTextSelection>()
                        .is_some_and(|g| g.0.owner == Some(owner_id))
                {
                    cx.update_default_global::<GlobalTextSelection, _>(|g, _| g.0.clear());
                    cx.notify(current_view);
                }
            });
        }

        // Mouse move: extend selection smoothly while left-dragging.
        {
            let text = self.text.clone();
            let text_layout = text_layout.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let is_dragging = cx
                    .try_global::<GlobalTextSelection>()
                    .is_some_and(|g| g.0.owner == Some(owner_id) && g.0.dragging);
                if !is_dragging {
                    return;
                }
                if event.pressed_button != Some(MouseButton::Left) {
                    cx.update_default_global::<GlobalTextSelection, _>(|g, _| {
                        g.0.dragging = false;
                    });
                    return;
                }

                let ix = closest_index_for_point(&text, &text_layout, bounds, event.position);
                let mut changed = false;
                cx.update_default_global::<GlobalTextSelection, _>(|g, _| {
                    let (new_anchor, new_head) = match &g.0.drag_mode {
                        SelectionDragMode::Char => (g.0.anchor, ix),
                        SelectionDragMode::Word(base) => {
                            let hovered = utf16::word_range_at(&text, ix);
                            if hovered.start < base.start {
                                (base.end, hovered.start)
                            } else {
                                (base.start, hovered.end.max(base.end))
                            }
                        }
                        SelectionDragMode::Line(base) => {
                            let ls = utf16::line_start_offset(&text, ix);
                            let le = utf16::line_end_offset(&text, ix);
                            if ls < base.start {
                                (base.end, ls)
                            } else {
                                (base.start, le.max(base.end))
                            }
                        }
                    };
                    if g.0.anchor != new_anchor || g.0.head != new_head {
                        g.0.anchor = new_anchor;
                        g.0.head = new_head;
                        let range = g.0.ordered_range();
                        text.get(range)
                            .unwrap_or("")
                            .clone_into(&mut g.0.selected_text);
                        changed = true;
                    }
                });
                if changed {
                    cx.notify(current_view);
                }
            });
        }

        // Mouse up: finish drag or open link if it was a clean click inside a link range.
        {
            let hitbox = hitbox.clone();
            let text_layout = text_layout.clone();
            let link_ranges = std::mem::take(&mut self.link_ranges);
            let link_urls = std::mem::take(&mut self.link_urls);
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                    return;
                }
                let link_to_open = cx.try_global::<GlobalTextSelection>().and_then(|g| {
                    if g.0.owner != Some(owner_id) {
                        return None;
                    }
                    let clicked_link = (g.0.anchor == g.0.head)
                        .then_some(g.0.mouse_down_link_ix)
                        .flatten();
                    Some(clicked_link)
                });
                let Some(clicked_link) = link_to_open else {
                    return;
                };
                cx.update_default_global::<GlobalTextSelection, _>(|g, _| {
                    g.0.dragging = false;
                    g.0.mouse_down_link_ix = None;
                });

                if let Some(link_ix) = clicked_link
                    && hitbox.is_hovered(window)
                    && let Ok(up_ix) = text_layout.index_for_position(event.position)
                    && link_ranges
                        .get(link_ix)
                        .is_some_and(|range| range.contains(&up_ix))
                    && let Some(url) = link_urls.get(link_ix)
                    && is_allowed_link_url(url)
                {
                    cx.open_url(url.trim());
                }
            });
        }
    }
}

fn closest_index_for_point(
    text: &str,
    text_layout: &TextLayout,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
) -> usize {
    if text.is_empty() || position.y < bounds.top() {
        return 0;
    }

    let line_height = text_layout.line_height();
    let mut line_top = bounds.top();
    let mut line_start = 0usize;

    for raw_line in text.split('\n') {
        let Some(layout) = text_layout.line_layout_for_index(line_start) else {
            break;
        };
        let total_h = layout.size(line_height).height;
        if position.y < line_top + total_h {
            let max_local_y = (total_h - px(0.001)).max(px(0.0));
            let local_y = (position.y - line_top).clamp(px(0.0), max_local_y);
            let local_x = (position.x - bounds.left()).max(px(0.0));
            let byte_in_line =
                match layout.closest_index_for_position(point(local_x, local_y), line_height) {
                    Ok(ix) | Err(ix) => ix,
                };
            return utf16::clamp_char_boundary(text, line_start + byte_in_line.min(raw_line.len()));
        }
        line_top += total_h;
        line_start = line_start.saturating_add(raw_line.len() + 1);
    }

    text.len()
}

fn wrap_boundary_index(layout: &WrappedLineLayout, boundary: gpui::WrapBoundary) -> Option<usize> {
    layout
        .unwrapped_layout
        .runs
        .get(boundary.run_ix)
        .and_then(|run| run.glyphs.get(boundary.glyph_ix))
        .map(|glyph| glyph.index)
}

fn compute_selectable_quads(
    text: &str,
    text_layout: &TextLayout,
    bounds: Bounds<Pixels>,
    selection: Range<usize>,
    selection_bg: Hsla,
) -> Vec<PaintQuad> {
    if text.is_empty() || selection.is_empty() {
        return Vec::new();
    }

    let line_height = text_layout.line_height();
    let mut line_top = bounds.top();
    let mut line_start = 0usize;
    let mut quads = Vec::new();

    for raw_line in text.split('\n') {
        let line_len = raw_line.len();
        let line_end = line_start + line_len;
        let Some(layout) = text_layout.line_layout_for_index(line_start) else {
            break;
        };
        let total_h = layout.size(line_height).height;

        if selection.end >= line_start && selection.start <= line_end {
            let wrap_boundaries = layout.wrap_boundaries();
            let row_count = wrap_boundaries.len() + 1;
            for row_ix in 0..row_count {
                let row_local_start = if row_ix == 0 {
                    0
                } else {
                    wrap_boundaries
                        .get(row_ix - 1)
                        .and_then(|b| wrap_boundary_index(&layout, *b))
                        .unwrap_or(0)
                };
                let row_local_end = wrap_boundaries
                    .get(row_ix)
                    .and_then(|b| wrap_boundary_index(&layout, *b))
                    .unwrap_or(line_len);

                let row_abs_start = line_start + row_local_start;
                let row_abs_end = line_start + row_local_end;

                if selection.end < row_abs_start || selection.start > row_abs_end {
                    continue;
                }

                let hl_start = selection
                    .start
                    .max(row_abs_start)
                    .saturating_sub(line_start);
                let hl_end = selection.end.min(row_abs_end).saturating_sub(line_start);

                let row_start_x = layout.unwrapped_layout.x_for_index(row_local_start);
                let x0 = layout.unwrapped_layout.x_for_index(hl_start) - row_start_x;
                let mut x1 = layout.unwrapped_layout.x_for_index(hl_end) - row_start_x;

                let is_last_row = row_ix + 1 == row_count;
                if is_last_row && selection.end > line_end {
                    x1 += px(NEWLINE_SELECTION_WIDTH);
                }

                if x1 > x0 {
                    let row_y = line_top + line_height * u16_to_f32(row_ix);
                    quads.push(fill(
                        Bounds::from_corners(
                            point(bounds.left() + x0, row_y),
                            point(bounds.left() + x1, row_y + line_height),
                        ),
                        selection_bg,
                    ));
                }
            }
        }

        line_top += total_h;
        line_start = line_end + 1;
    }

    quads
}

fn u16_to_f32(value: usize) -> f32 {
    f32::from(u16::try_from(value).unwrap_or(u16::MAX))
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
    let mut selectable = SelectableText::new(
        id,
        SharedString::from(built.text),
        built.runs,
        theme.selection_bg,
    );
    if !built.link_ranges.is_empty() {
        selectable = selectable.with_links(built.link_ranges, built.link_urls);
    }
    selectable.into_any_element()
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

/// Render plain multi-line text using a single [`SelectableText`] element with crisp typography,
/// mouse click-drag selection + `Cmd+C` copy, and CJK-safe line preservation (ideal for user
/// messages, thinking blocks, and raw tool output).
pub fn render_selectable_plain_text(
    id: impl Into<ElementId>,
    text: &str,
    monospace: bool,
    theme: &MedalTheme,
) -> AnyElement {
    let root_id: ElementId = id.into();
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

    let container = div()
        .id(root_id.clone())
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

    let normalized = normalize_plain_display_text(text);
    let run = TextRun {
        len: normalized.len(),
        font: base_font,
        color: theme.text_primary,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let text_id = child_element_id(&root_id, "sel");
    container
        .child(SelectableText::new(
            text_id,
            SharedString::from(normalized),
            vec![run],
            theme.selection_bg,
        ))
        .into_any_element()
}

fn normalize_plain_display_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let clean = line.strip_suffix('\r').unwrap_or(line);
        if clean.contains('\t') {
            out.push_str(&clean.replace('\t', "    "));
        } else {
            out.push_str(clean);
        }
    }
    out
}

/// Render actively streaming Markdown using the dedicated streaming cache so unchanged frames
/// reuse the parsed [`ParsedMarkdown`] in O(1) without polluting the committed document LRU cache.
pub fn render_streaming_markdown_blocks(
    id: impl Into<ElementId>,
    markdown: &str,
    theme: &MedalTheme,
) -> AnyElement {
    let root_id: ElementId = id.into();
    let parsed = parse_streaming_markdown_cached(markdown, theme);
    render_parsed_markdown_root(&root_id, &parsed, theme, None)
}

/// Render a pre-parsed [`ParsedMarkdown`] directly (ideal when a caller holds its own
/// [`StreamingMarkdownCache`] or pre-fetched `Arc<ParsedMarkdown>`).
pub fn render_parsed_markdown(
    id: impl Into<ElementId>,
    parsed: &ParsedMarkdown,
    theme: &MedalTheme,
    on_copy_code: Option<&CopyCodeHandler>,
) -> AnyElement {
    let root_id: ElementId = id.into();
    render_parsed_markdown_root(&root_id, parsed, theme, on_copy_code)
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

fn build_joined_code_runs(
    highlighted: &[HighlightedCodeLine],
    mono_font: &Font,
    default_color: Hsla,
) -> (String, Vec<TextRun>) {
    let total_bytes: usize = highlighted
        .iter()
        .map(|l| l.text.len())
        .sum::<usize>()
        .saturating_add(highlighted.len().saturating_sub(1));
    let mut joined = String::with_capacity(total_bytes);
    let mut runs = Vec::with_capacity(highlighted.len().saturating_mul(2).max(1));

    for (idx, line) in highlighted.iter().enumerate() {
        if idx > 0 {
            joined.push('\n');
            runs.push(TextRun {
                len: 1,
                font: mono_font.clone(),
                color: default_color,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
        if !line.text.is_empty() {
            joined.push_str(&line.text);
            runs.extend(line.to_text_runs(mono_font, default_color));
        }
    }

    (joined, runs)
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
        .flex_row()
        .items_start()
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_mono())
        .line_height(relative(1.45))
        .text_color(theme.text_primary);

    if highlighted.is_empty() {
        body = body.child(div().child(" "));
    } else {
        if show_line_numbers {
            let mut gutter_text =
                String::with_capacity(highlighted.len().saturating_mul(gutter_digits + 1));
            for idx in 0..highlighted.len() {
                if idx > 0 {
                    gutter_text.push('\n');
                }
                let line_no = idx.saturating_add(1);
                let _ = std::fmt::Write::write_fmt(
                    &mut gutter_text,
                    format_args!("{line_no:>gutter_digits$}"),
                );
            }
            body = body.child(
                div()
                    .flex_shrink_0()
                    .pr(MedalTheme::space_3())
                    .text_color(theme.text_muted)
                    .whitespace_nowrap()
                    .child(SharedString::from(gutter_text)),
            );
        }

        let (joined_text, runs) =
            build_joined_code_runs(highlighted, &mono_font, theme.text_primary);
        let code_content: AnyElement = if joined_text.is_empty() {
            div().child(" ").into_any_element()
        } else {
            let code_id = child_element_id(block_id, "code-sel");
            SelectableText::new(
                code_id,
                SharedString::from(joined_text),
                runs,
                theme.selection_bg,
            )
            .into_any_element()
        };
        body = body.child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .child(code_content),
        );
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
        let marker: AnyElement = if let Some(checked) = item.task_checked {
            let (icon_name, color) = if checked {
                (IconName::CheckSquare, theme.success)
            } else {
                (IconName::SquareUnchecked, theme.text_muted)
            };
            div()
                .flex_shrink_0()
                .min_w(px(16.0))
                .h(px(21.0))
                .flex()
                .items_center()
                .child(icons::icon_sm(icon_name, color))
                .into_any_element()
        } else {
            let (marker_text, marker_color) = if ordered {
                let num = start.saturating_add(u64::try_from(idx).unwrap_or(u64::MAX));
                (format!("{num}."), theme.text_muted)
            } else {
                let bullet = match list_depth {
                    0 => "•",
                    1 => "◦",
                    _ => "▪",
                };
                (bullet.to_owned(), theme.accent)
            };
            div()
                .flex_shrink_0()
                .min_w(px(16.0))
                .text_size(MedalTheme::text_md())
                .line_height(relative(1.55))
                .text_color(marker_color)
                .child(SharedString::from(marker_text))
                .into_any_element()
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
            .child(marker)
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

    let mut table_rows = div().min_w_full().flex().flex_col();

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
                .min_w(px(108.0))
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

        table_rows = table_rows.child(header_row);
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
                .min_w(px(108.0))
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

        table_rows = table_rows.child(row_el);
    }

    let scroll_id = child_element_id(block_id, "tbl-x");
    div()
        .w_full()
        .rounded(MedalTheme::radius_md())
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .child(
            div()
                .id(scroll_id)
                .w_full()
                .overflow_x_scroll()
                .child(table_rows),
        )
        .into_any_element()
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
        let _el_stream = render_streaming_markdown_blocks("md-stream", sample, &dark);
        let _copy = copy_text_button("copy-1", "Copy", "hello", &dark);
        let _plain = render_selectable_plain_text("plain-1", "line 1\n\nline 3\t中文", true, &dark);
        let _plain_empty = render_selectable_plain_text("plain-empty", "", false, &light);
    }

    #[test]
    fn markdown_cache_enforces_byte_budget_and_streaming_cache_reuses_arc() {
        let dark = MedalTheme::dark();
        let doc_a = parse_markdown("# Alpha\n\nParagraph text for testing cache size.", &dark);
        let doc_a_bytes = estimate_parsed_markdown_bytes(&doc_a);
        let budget = doc_a_bytes.saturating_add(64);

        let mut cache = MarkdownCache::with_limits(32, budget);
        let a1 = cache.get_or_parse("# Alpha\n\nParagraph text for testing cache size.", &dark);
        assert_eq!(cache.len(), 1);
        assert!(cache.total_bytes() <= budget);

        let _b1 = cache.get_or_parse("# Beta\n\nAnother paragraph that evicts alpha.", &dark);
        assert!(cache.total_bytes() <= budget);

        // Oversized single document bypasses caching without evicting existing entries.
        let before = cache.len();
        let giant = "word ".repeat(4000);
        let _giant_parsed = cache.get_or_parse(&giant, &dark);
        assert_eq!(cache.len(), before);
        let _ = a1;

        // Streaming cache returns identical Arc on unchanged frames and refreshes on token delta.
        let mut streaming = StreamingMarkdownCache::new();
        let s1 = streaming.get_or_parse("```rust\nfn main() {", &dark);
        let s2 = streaming.get_or_parse("```rust\nfn main() {", &dark);
        assert!(Arc::ptr_eq(&s1, &s2));
        let s3 = streaming.get_or_parse("```rust\nfn main() {\n    println!(\"hi\");", &dark);
        assert!(!Arc::ptr_eq(&s1, &s3));
        assert!(streaming.len() <= 2);

        // Global streaming helper returns identical Arc on hit.
        let gs1 = parse_streaming_markdown_cached("Hello **streaming**", &dark);
        let gs2 = parse_streaming_markdown_cached("Hello **streaming**", &dark);
        assert!(Arc::ptr_eq(&gs1, &gs2));
    }

    #[gpui::test]
    fn selectable_text_double_click_drag_and_cmd_c_copies_snippet(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Render};

        struct SelectableHost {
            text: SharedString,
        }

        impl Render for SelectableHost {
            fn render(
                &mut self,
                _window: &mut Window,
                cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
                div()
                    .size_full()
                    .p(px(12.0))
                    .child(render_selectable_plain_text(
                        "host-plain",
                        &self.text,
                        false,
                        &theme,
                    ))
            }
        }

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let (_view, vcx) = cx.add_window_view(|window, _cx| {
            window.activate_window();
            SelectableHost {
                text: SharedString::new_static("hello selectable world\nsecond line"),
            }
        });
        vcx.run_until_parked();

        // Double-click near the first word ("hello") and copy with Cmd+C.
        let click_pos = point(px(20.0), px(20.0));
        vcx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: click_pos,
            modifiers: Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });
        vcx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: click_pos,
            modifiers: Modifiers::none(),
            click_count: 2,
        });
        vcx.run_until_parked();

        vcx.simulate_keystrokes("cmd-c");
        vcx.run_until_parked();

        let copied = vcx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("hello"));

        // Escape clears the active selection cleanly.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|_window, cx| {
            assert!(
                cx.try_global::<GlobalTextSelection>()
                    .is_none_or(|g| g.0.ordered_range().is_empty())
            );
        });
    }

    #[gpui::test]
    fn focused_editor_with_empty_selection_allows_cmd_c_for_selectable_text(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            AppContext as _, Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Render,
        };

        use crate::ui::primitives::TextEditor;

        struct ComposerAndChatHost {
            editor: Entity<TextEditor>,
        }

        impl Render for ComposerAndChatHost {
            fn render(
                &mut self,
                _window: &mut Window,
                cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .p(px(12.0))
                    .gap(px(12.0))
                    .child(render_selectable_plain_text(
                        "chat-snippet",
                        "copied_from_chat other",
                        false,
                        &theme,
                    ))
                    .child(self.editor.clone())
            }
        }

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let (host, vcx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| TextEditor::single_line("Type...", cx));
            editor.update(cx, |ed, cx| ed.set_text("editor_draft", cx));
            window.activate_window();
            window.focus(&editor.read(cx).focus_handle());
            ComposerAndChatHost { editor }
        });
        vcx.run_until_parked();

        // Double-click "copied_from_chat" while the composer TextEditor stays focused with empty selection.
        let click_pos = point(px(20.0), px(20.0));
        vcx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: click_pos,
            modifiers: Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });
        vcx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: click_pos,
            modifiers: Modifiers::none(),
            click_count: 2,
        });
        vcx.run_until_parked();

        vcx.simulate_keystrokes("cmd-c");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("copied_from_chat")
        );

        // Once the TextEditor has its own selection, Cmd+C copies the editor selection instead.
        let editor = host.read_with(vcx, |h, _| h.editor.clone());
        vcx.simulate_keystrokes("cmd-a cmd-c");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("editor_draft")
        );
        let _ = editor;
    }
}
