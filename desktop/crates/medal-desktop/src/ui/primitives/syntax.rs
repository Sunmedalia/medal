//! Background-warmed `syntect` syntax highlighting engine for bare-GPUI rendering.
//!
//! Syntax and theme sets are lazily initialized inside global [`OnceLock`] cells and can be
//! prewarmed off the UI thread at startup via [`prewarm_syntax_highlighter`] so the first code
//! block renders with zero frame hitch.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{Font, FontWeight, HighlightStyle, Hsla, Rgba, TextRun, UnderlineStyle, px};
use syntect::highlighting::{
    FontStyle as SyntectFontStyle, HighlightIterator, HighlightState, Highlighter, ThemeSet,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

use crate::theme::MedalTheme;

/// Maximum number of lines per code block processed by `syntect` to keep UI latency bounded.
pub const MAX_SYNTECT_HIGHLIGHT_LINES: usize = 600;
/// Maximum byte length of a single line processed by `syntect` (longer lines stay plain text).
pub const MAX_SYNTECT_LINE_BYTES: usize = 2048;
/// Default maximum number of highlighted code blocks kept in the global cache.
pub const CODE_BLOCK_CACHE_MAX_ENTRIES: usize = 128;
/// Default maximum estimated memory footprint (`4 MiB`) of the global highlighted code cache.
pub const CODE_BLOCK_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<ThemeSet> = OnceLock::new();
static PREWARM_STARTED: AtomicBool = AtomicBool::new(false);
static CODE_CACHE: OnceLock<Mutex<CodeBlockCache>> = OnceLock::new();

/// A single syntax-highlighted source line with UTF-8 byte ranges for GPUI [`gpui::StyledText`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightedCodeLine {
    /// Display text for this line without trailing CR/LF (tabs expanded to 4 spaces).
    pub text: String,
    /// Sorted, non-overlapping, UTF-8 char-boundary-valid `(byte_range, HighlightStyle)` spans.
    pub highlights: Vec<(Range<usize>, HighlightStyle)>,
}

impl HighlightedCodeLine {
    /// Convert this highlighted line into exhaustive GPUI [`TextRun`] segments covering `self.text`.
    ///
    /// Guarantees that the sum of returned run lengths equals `self.text.len()` and every split
    /// falls on a valid UTF-8 character boundary.
    pub fn to_text_runs(&self, base_font: &Font, default_color: Hsla) -> Vec<TextRun> {
        if self.text.is_empty() {
            return Vec::new();
        }
        let mut runs = Vec::with_capacity(self.highlights.len().saturating_mul(2).max(1));
        let mut cursor = 0usize;
        let len = self.text.len();

        for (range, style) in &self.highlights {
            let start = range.start.min(len);
            let end = range.end.min(len);
            if start < cursor
                || start >= end
                || !self.text.is_char_boundary(start)
                || !self.text.is_char_boundary(end)
            {
                continue;
            }
            if start > cursor {
                runs.push(plain_run(start - cursor, base_font, default_color));
            }
            let mut font = base_font.clone();
            if let Some(weight) = style.font_weight {
                font.weight = weight;
            }
            if let Some(font_style) = style.font_style {
                font.style = font_style;
            }
            runs.push(TextRun {
                len: end - start,
                font,
                color: style.color.unwrap_or(default_color),
                background_color: style.background_color,
                underline: style.underline,
                strikethrough: style.strikethrough,
            });
            cursor = end;
        }

        if cursor < len {
            runs.push(plain_run(len - cursor, base_font, default_color));
        }

        runs
    }
}

fn plain_run(len: usize, base_font: &Font, default_color: Hsla) -> TextRun {
    TextRun {
        len,
        font: base_font.clone(),
        color: default_color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme_set() -> &'static ThemeSet {
    THEME_SET.get_or_init(ThemeSet::load_defaults)
}

static PREWARM_READY_TX: OnceLock<tokio::sync::watch::Sender<bool>> = OnceLock::new();

fn prewarm_ready_tx() -> &'static tokio::sync::watch::Sender<bool> {
    PREWARM_READY_TX.get_or_init(|| tokio::sync::watch::channel(is_syntax_engine_ready()).0)
}

/// Subscribe to a one-shot readiness notification that flips to `true` as soon as
/// [`prewarm_syntax_highlighter`] finishes loading `syntect` syntax and theme sets.
pub fn subscribe_syntax_ready() -> tokio::sync::watch::Receiver<bool> {
    let tx = prewarm_ready_tx();
    if is_syntax_engine_ready() {
        let _ = tx.send(true);
    }
    tx.subscribe()
}

/// Spawn a detached background thread to pre-load `syntect` syntax and theme sets off the UI
/// thread. Calling this multiple times is cheap and idempotent.
pub fn prewarm_syntax_highlighter() {
    if is_syntax_engine_ready() {
        let _ = prewarm_ready_tx().send(true);
        return;
    }
    if PREWARM_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let ready_tx = prewarm_ready_tx();
    let spawned = std::thread::Builder::new()
        .name("medal-syntect-prewarm".to_owned())
        .spawn(move || {
            let _ = syntax_set();
            let _ = theme_set();
            let _ = ready_tx.send(true);
        });
    if spawned.is_err() {
        PREWARM_STARTED.store(false, Ordering::Release);
    }
}

/// Trigger asynchronous warm-up of `syntect` syntax & theme sets.
///
/// Alias for [`prewarm_syntax_highlighter`] preserved for contract compatibility.
pub fn warm_syntax_engine() {
    prewarm_syntax_highlighter();
}

/// Return `true` once both global `syntect` syntax and theme sets have been initialized.
pub fn is_syntax_engine_ready() -> bool {
    SYNTAX_SET.get().is_some() && THEME_SET.get().is_some()
}

/// Map common Markdown fence language tags and aliases onto tokens recognized by `syntect`'s
/// built-in syntax set.
pub fn map_language_alias(lang: &str) -> Option<&'static str> {
    let token = normalize_lang_token(lang);
    match token.as_str() {
        "rs" | "rust" => Some("rs"),
        "ts" | "tsx" | "jsx" | "mjs" | "cjs" | "typescript" | "javascript" | "js" => Some("js"),
        "zsh" | "fish" | "dockerfile" | "docker" | "bash" | "shell" | "shellsession"
        | "console" | "sh" => Some("sh"),
        "toml" | "yml" | "yaml" => Some("yaml"),
        "kt" | "kts" | "kotlin" => Some("java"),
        "py3" | "python3" | "python" | "pyi" | "py" => Some("py"),
        "rb" | "ruby" => Some("rb"),
        "cs" | "csharp" | "c#" => Some("cs"),
        "cpp" | "cxx" | "cc" | "hpp" | "hh" | "c++" => Some("cpp"),
        "md" | "markdown" => Some("md"),
        "jsonc" | "jsonl" | "ndjson" => Some("json"),
        "golang" | "go" => Some("go"),
        "objc" | "objective-c" => Some("m"),
        "htm" | "xhtml" => Some("html"),
        "scss" | "sass" | "less" => Some("css"),
        "proto" | "protobuf" => Some("c"),
        "postgres" | "postgresql" | "sqlite" | "mysql" => Some("sql"),
        "makefile" | "mk" => Some("make"),
        _ => None,
    }
}

fn normalize_lang_token(lang: &str) -> String {
    lang.trim()
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn resolve_syntax<'a>(ss: &'a SyntaxSet, lang: &str) -> &'a SyntaxReference {
    let norm = normalize_lang_token(lang);
    if norm.is_empty() {
        return ss.find_syntax_plain_text();
    }
    if let Some(syntax) = ss.find_syntax_by_token(&norm) {
        return syntax;
    }
    if let Some(alias) = map_language_alias(&norm)
        && let Some(syntax) = ss.find_syntax_by_token(alias)
    {
        return syntax;
    }
    ss.find_syntax_plain_text()
}

fn select_syntect_theme<'a>(
    ts: &'a ThemeSet,
    is_dark: bool,
    preferred_name: Option<&str>,
) -> Option<&'a syntect::highlighting::Theme> {
    if let Some(name) = preferred_name
        && let Some(theme) = ts.themes.get(name)
    {
        return Some(theme);
    }
    let fallbacks = if is_dark {
        [
            "base16-ocean.dark",
            "base16-eighties.dark",
            "base16-mocha.dark",
        ]
    } else {
        ["InspiredGitHub", "Solarized (light)", "base16-ocean.light"]
    };
    for name in fallbacks {
        if let Some(theme) = ts.themes.get(name) {
            return Some(theme);
        }
    }
    ts.themes.values().next()
}

fn expand_tabs(raw: &str) -> String {
    if raw.contains('\t') {
        raw.replace('\t', "    ")
    } else {
        raw.to_owned()
    }
}

fn syntect_style_to_gpui(style: syntect::highlighting::Style) -> HighlightStyle {
    let color = Rgba {
        r: f32::from(style.foreground.r) / 255.0,
        g: f32::from(style.foreground.g) / 255.0,
        b: f32::from(style.foreground.b) / 255.0,
        a: f32::from(style.foreground.a) / 255.0,
    };
    HighlightStyle {
        color: Some(color.into()),
        font_weight: style
            .font_style
            .contains(SyntectFontStyle::BOLD)
            .then_some(FontWeight::BOLD),
        font_style: style
            .font_style
            .contains(SyntectFontStyle::ITALIC)
            .then_some(gpui::FontStyle::Italic),
        underline: style
            .font_style
            .contains(SyntectFontStyle::UNDERLINE)
            .then_some(UnderlineStyle {
                thickness: px(1.0),
                color: None,
                wavy: false,
            }),
        ..HighlightStyle::default()
    }
}

fn push_merged_highlight(
    out: &mut Vec<(Range<usize>, HighlightStyle)>,
    range: Range<usize>,
    style: HighlightStyle,
) {
    if range.start >= range.end {
        return;
    }
    if let Some((prev_range, prev_style)) = out.last_mut()
        && prev_range.end == range.start
        && *prev_style == style
    {
        prev_range.end = range.end;
        return;
    }
    out.push((range, style));
}

fn highlight_diff_lines(code: &str, theme: &MedalTheme) -> Vec<HighlightedCodeLine> {
    code.lines()
        .map(|raw| {
            let text = expand_tabs(raw);
            let style = if text.starts_with("+++")
                || text.starts_with("---")
                || text.starts_with("diff --git")
                || text.starts_with("index ")
            {
                Some(HighlightStyle {
                    color: Some(theme.text_muted),
                    font_weight: Some(FontWeight::SEMIBOLD),
                    ..HighlightStyle::default()
                })
            } else if text.starts_with("@@") {
                Some(HighlightStyle {
                    color: Some(theme.diff_hunk_fg),
                    background_color: Some(theme.diff_hunk_bg),
                    ..HighlightStyle::default()
                })
            } else if text.starts_with('+') {
                Some(HighlightStyle {
                    color: Some(theme.diff_add_fg),
                    background_color: Some(theme.diff_add_bg),
                    ..HighlightStyle::default()
                })
            } else if text.starts_with('-') {
                Some(HighlightStyle {
                    color: Some(theme.diff_del_fg),
                    background_color: Some(theme.diff_del_bg),
                    ..HighlightStyle::default()
                })
            } else {
                None
            };
            let highlights = match style {
                Some(hl) if !text.is_empty() => vec![(0..text.len(), hl)],
                _ => Vec::new(),
            };
            HighlightedCodeLine { text, highlights }
        })
        .collect()
}

fn plain_code_lines(code: &str) -> Vec<HighlightedCodeLine> {
    code.lines()
        .map(|raw| HighlightedCodeLine {
            text: expand_tabs(raw),
            highlights: Vec::new(),
        })
        .collect()
}

/// Deterministic 128-bit digest (paired FNV-1a + independent split-prime hash) for zero-copy cache
/// keys without retaining duplicate raw source strings in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CodeKey {
    hash_primary: u64,
    hash_secondary: u64,
    len: usize,
    is_dark: bool,
}

fn canonical_cache_lang(norm: &str) -> &str {
    if matches!(norm, "diff" | "patch") {
        return "diff";
    }
    map_language_alias(norm).unwrap_or(norm)
}

impl CodeKey {
    fn new(lang_norm: &str, code: &str, is_dark: bool) -> Self {
        let canonical = canonical_cache_lang(lang_norm);
        let (h1, h2) = dual_hash_parts(&[canonical.as_bytes(), &[0xFF], code.as_bytes()]);
        Self {
            hash_primary: h1,
            hash_secondary: h2,
            len: code.len(),
            is_dark,
        }
    }
}

fn dual_hash_parts(parts: &[&[u8]]) -> (u64, u64) {
    // Primary: 64-bit FNV-1a.
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    // Secondary: independent 64-bit multiplicative mixing hash (xxHash64-style primes).
    let mut h2: u64 = 0x9e37_79b9_7f4a_7c15;
    for part in parts {
        for &byte in *part {
            h1 ^= u64::from(byte);
            h1 = h1.wrapping_mul(0x0100_0000_01b3);

            h2 = h2.rotate_left(7) ^ u64::from(byte);
            h2 = h2.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        }
        // Domain separator between chunks so ("a", "bc") != ("ab", "c").
        h2 ^= 0x94d0_49bb_1331_11eb;
        h2 = h2.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    h2 ^= h2 >> 30;
    h2 = h2.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h2 ^= h2 >> 27;
    (h1, h2)
}

/// Estimate the heap + struct byte footprint of a highlighted line slice for cache accounting.
pub fn estimate_highlighted_lines_bytes(lines: &[HighlightedCodeLine]) -> usize {
    let base = std::mem::size_of_val(lines);
    let inner: usize = lines
        .iter()
        .map(|line| {
            line.text.capacity().saturating_add(
                line.highlights
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(Range<usize>, HighlightStyle)>()),
            )
        })
        .sum();
    base.saturating_add(inner)
}

struct CachedBlock {
    lines: Arc<[HighlightedCodeLine]>,
    approx_bytes: usize,
    last_used: u64,
}

/// Bounded entry- and byte-budgeted LRU cache storing shared [`HighlightedCodeLine`] slices.
pub struct CodeBlockCache {
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    tick: u64,
    entries: HashMap<CodeKey, CachedBlock>,
}

impl std::fmt::Debug for CodeBlockCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeBlockCache")
            .field("entries", &self.entries.len())
            .field("max_entries", &self.max_entries)
            .field("total_bytes", &self.total_bytes)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl CodeBlockCache {
    /// Create a bounded code-block cache enforcing both `max_entries` and `max_bytes` caps.
    pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        let cap = max_entries.max(1);
        Self {
            max_entries: cap,
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            tick: 0,
            entries: HashMap::with_capacity(cap.min(256)),
        }
    }

    /// Return the current number of cached code blocks.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return `true` when no code blocks are cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the current estimated byte footprint retained in the cache.
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Remove all cached entries and reset byte accounting.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn get(&mut self, key: CodeKey) -> Option<Arc<[HighlightedCodeLine]>> {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        let hit = self.entries.get_mut(&key)?;
        hit.last_used = now;
        Some(Arc::clone(&hit.lines))
    }

    fn insert(&mut self, key: CodeKey, lines: Arc<[HighlightedCodeLine]>) {
        let approx_bytes = estimate_highlighted_lines_bytes(&lines);
        if approx_bytes > self.max_bytes {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.approx_bytes);
        }

        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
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

        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.insert(
            key,
            CachedBlock {
                lines,
                approx_bytes,
                last_used: now,
            },
        );
    }

    /// Look up or highlight and insert a code block under this cache's entry and byte caps.
    pub fn get_or_highlight(
        &mut self,
        code: &str,
        lang: &str,
        is_dark: bool,
        theme: &MedalTheme,
    ) -> Arc<[HighlightedCodeLine]> {
        if code.is_empty() {
            return Arc::from([]);
        }
        let norm = normalize_lang_token(lang);
        let is_diff = matches!(norm.as_str(), "diff" | "patch");
        if !is_diff && !cfg!(test) && !is_syntax_engine_ready() {
            prewarm_syntax_highlighter();
            return Arc::from(plain_code_lines(code));
        }

        let key = CodeKey::new(&norm, code, is_dark);
        if let Some(hit) = self.get(key) {
            return hit;
        }

        let lines: Arc<[HighlightedCodeLine]> = if is_diff {
            Arc::from(highlight_diff_lines(code, theme))
        } else {
            Arc::from(highlight_code_to_runs(code, lang, is_dark, theme))
        };
        self.insert(key, Arc::clone(&lines));
        lines
    }
}

fn global_code_cache() -> &'static Mutex<CodeBlockCache> {
    CODE_CACHE.get_or_init(|| {
        Mutex::new(CodeBlockCache::with_limits(
            CODE_BLOCK_CACHE_MAX_ENTRIES,
            CODE_BLOCK_CACHE_MAX_BYTES,
        ))
    })
}

/// Highlight `code` line-by-line into shared GPUI [`HighlightStyle`] runs bounded to
/// [`MAX_SYNTECT_HIGHLIGHT_LINES`] lines and [`MAX_SYNTECT_LINE_BYTES`] bytes per line, using a
/// bounded process-wide byte- and entry-capped LRU cache (`Arc<[HighlightedCodeLine]>`, zero-clone
/// on cache hits).
///
/// Outside tests, if [`prewarm_syntax_highlighter`] has not finished loading yet, returns plain
/// unhighlighted lines immediately without caching them or blocking the UI thread.
pub fn highlight_code_to_runs_cached(
    code: &str,
    lang: &str,
    is_dark: bool,
    theme: &MedalTheme,
) -> Arc<[HighlightedCodeLine]> {
    if code.is_empty() {
        return Arc::from([]);
    }

    let norm = normalize_lang_token(lang);
    let is_diff = matches!(norm.as_str(), "diff" | "patch");
    if !is_diff && !cfg!(test) && !is_syntax_engine_ready() {
        prewarm_syntax_highlighter();
        return Arc::from(plain_code_lines(code));
    }

    let key = CodeKey::new(&norm, code, is_dark);
    let cache = global_code_cache();
    if let Ok(mut guard) = cache.lock()
        && let Some(hit) = guard.get(key)
    {
        return hit;
    }

    let lines: Arc<[HighlightedCodeLine]> = if is_diff {
        Arc::from(highlight_diff_lines(code, theme))
    } else {
        Arc::from(highlight_code_to_runs(code, lang, is_dark, theme))
    };

    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, Arc::clone(&lines));
    }
    lines
}

/// Highlight `code` line-by-line into GPUI [`HighlightStyle`] runs bounded to
/// [`MAX_SYNTECT_HIGHLIGHT_LINES`] lines and [`MAX_SYNTECT_LINE_BYTES`] bytes per line.
///
/// Outside tests, if [`prewarm_syntax_highlighter`] has not finished loading yet, returns plain
/// unhighlighted lines immediately instead of blocking the UI thread.
///
/// Lines beyond the highlighting cap are still returned verbatim without styling so large outputs
/// never truncate content or stall the UI thread.
pub fn highlight_code_to_runs(
    code: &str,
    lang: &str,
    is_dark: bool,
    theme: &MedalTheme,
) -> Vec<HighlightedCodeLine> {
    if code.is_empty() {
        return Vec::new();
    }

    let norm = normalize_lang_token(lang);
    if matches!(norm.as_str(), "diff" | "patch") {
        return highlight_diff_lines(code, theme);
    }

    if !cfg!(test) && !is_syntax_engine_ready() {
        prewarm_syntax_highlighter();
        return plain_code_lines(code);
    }

    let ss = syntax_set();
    let ts = theme_set();
    let preferred = (theme.is_dark == is_dark).then_some(theme.syntect_theme_name());
    let Some(st_theme) = select_syntect_theme(ts, is_dark, preferred) else {
        return plain_code_lines(code);
    };

    let syntax = resolve_syntax(ss, &norm);
    let mut parse_state = ParseState::new(syntax);
    let highlighter = Highlighter::new(st_theme);
    let mut highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
    let mut line_buf = String::new();
    let mut out = Vec::new();

    for (line_idx, raw_line) in code.lines().enumerate() {
        let display = expand_tabs(raw_line);
        if line_idx >= MAX_SYNTECT_HIGHLIGHT_LINES
            || display.len() > MAX_SYNTECT_LINE_BYTES
            || display.is_empty()
        {
            out.push(HighlightedCodeLine {
                text: display,
                highlights: Vec::new(),
            });
            continue;
        }

        line_buf.clear();
        line_buf.reserve(display.len().saturating_add(1));
        line_buf.push_str(&display);
        line_buf.push('\n');

        let Ok(ops) = parse_state.parse_line(&line_buf, ss) else {
            out.push(HighlightedCodeLine {
                text: display,
                highlights: Vec::new(),
            });
            continue;
        };

        let mut highlights = Vec::new();
        let mut offset = 0usize;
        for (st, piece) in
            HighlightIterator::new(&mut highlight_state, &ops[..], &line_buf, &highlighter)
        {
            let start = offset;
            offset = offset.saturating_add(piece.len());
            let end = offset.min(display.len());
            if start < end && display.is_char_boundary(start) && display.is_char_boundary(end) {
                push_merged_highlight(&mut highlights, start..end, syntect_style_to_gpui(st));
            }
        }

        out.push(HighlightedCodeLine {
            text: display,
            highlights,
        });
    }

    out
}

/// Compute flat buffer-indexed GPUI [`HighlightStyle`] ranges directly against `code` without
/// altering tabs or line endings.
///
/// Useful when passing the original source string straight into
/// `StyledText::new(code).with_highlights(...)`.
pub fn highlight_code(
    code: &str,
    language: Option<&str>,
    is_dark: bool,
) -> Vec<(Range<usize>, HighlightStyle)> {
    if code.is_empty() {
        return Vec::new();
    }
    if !cfg!(test) && !is_syntax_engine_ready() {
        prewarm_syntax_highlighter();
        return Vec::new();
    }
    let ss = syntax_set();
    let ts = theme_set();
    let Some(st_theme) = select_syntect_theme(ts, is_dark, None) else {
        return Vec::new();
    };
    let syntax = resolve_syntax(ss, language.unwrap_or(""));
    let mut parse_state = ParseState::new(syntax);
    let highlighter = Highlighter::new(st_theme);
    let mut highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
    let mut line_buf = String::new();
    let mut spans = Vec::new();
    let mut line_base = 0usize;

    for (line_idx, raw_slice) in code.split_inclusive('\n').enumerate() {
        let slice_len = raw_slice.len();
        let trimmed_len = raw_slice.trim_end_matches(['\r', '\n']).len();

        if line_idx < MAX_SYNTECT_HIGHLIGHT_LINES
            && trimmed_len > 0
            && trimmed_len <= MAX_SYNTECT_LINE_BYTES
        {
            let parse_input: &str = if raw_slice.ends_with('\n') {
                raw_slice
            } else {
                line_buf.clear();
                line_buf.push_str(raw_slice);
                line_buf.push('\n');
                &line_buf
            };

            if let Ok(ops) = parse_state.parse_line(parse_input, ss) {
                let mut local_offset = 0usize;
                for (st, piece) in HighlightIterator::new(
                    &mut highlight_state,
                    &ops[..],
                    parse_input,
                    &highlighter,
                ) {
                    let local_start = local_offset;
                    local_offset = local_offset.saturating_add(piece.len());
                    let local_end = local_offset.min(trimmed_len);
                    if local_start < local_end {
                        let abs_start = line_base.saturating_add(local_start);
                        let abs_end = line_base.saturating_add(local_end);
                        if abs_end <= code.len()
                            && code.is_char_boundary(abs_start)
                            && code.is_char_boundary(abs_end)
                        {
                            push_merged_highlight(
                                &mut spans,
                                abs_start..abs_end,
                                syntect_style_to_gpui(st),
                            );
                        }
                    }
                }
            }
        }

        line_base = line_base.saturating_add(slice_len);
    }

    spans
}

#[cfg(test)]
mod tests {
    use gpui::font;

    use super::*;

    #[test]
    fn maps_common_language_aliases_and_resolves_syntaxes() {
        assert_eq!(map_language_alias("rs"), Some("rs"));
        assert_eq!(map_language_alias("ts"), Some("js"));
        assert_eq!(map_language_alias("TSX"), Some("js"));
        assert_eq!(map_language_alias("jsx"), Some("js"));
        assert_eq!(map_language_alias("zsh"), Some("sh"));
        assert_eq!(map_language_alias("fish"), Some("sh"));
        assert_eq!(map_language_alias("dockerfile"), Some("sh"));
        assert_eq!(map_language_alias("toml"), Some("yaml"));
        assert_eq!(map_language_alias("yml"), Some("yaml"));
        assert_eq!(map_language_alias("kt"), Some("java"));
        assert_eq!(map_language_alias("py3"), Some("py"));
        assert_eq!(map_language_alias("rust,no_run"), Some("rs"));
        assert_eq!(map_language_alias("unknown_xyz"), None);

        let ss = syntax_set();
        assert_ne!(
            resolve_syntax(ss, "tsx").name,
            ss.find_syntax_plain_text().name
        );
        assert_ne!(
            resolve_syntax(ss, "dockerfile").name,
            ss.find_syntax_plain_text().name
        );
        assert_ne!(
            resolve_syntax(ss, "toml").name,
            ss.find_syntax_plain_text().name
        );
        assert_eq!(
            resolve_syntax(ss, "not-a-real-lang").name,
            ss.find_syntax_plain_text().name
        );
    }

    #[test]
    fn prewarm_is_idempotent_and_populates_sets() {
        prewarm_syntax_highlighter();
        warm_syntax_engine();
        let _ = syntax_set();
        let _ = theme_set();
        assert!(is_syntax_engine_ready());
    }

    #[test]
    fn highlights_rust_in_dark_and_light_modes_with_valid_runs() {
        let dark = MedalTheme::dark();
        let light = MedalTheme::light();
        let code = "pub fn greet(name: &str) -> String {\n\tformat!(\"hello {name}\")\n}\n";

        let dark_lines = highlight_code_to_runs(code, "rs", true, &dark);
        let light_lines = highlight_code_to_runs(code, "rust", false, &light);

        assert_eq!(dark_lines.len(), 3);
        assert_eq!(light_lines.len(), 3);
        assert!(dark_lines[1].text.starts_with("    format!"));
        assert_ne!(dark_lines[0].highlights, Vec::new());
        assert_ne!(light_lines[0].highlights, Vec::new());
        assert_ne!(dark_lines[0].highlights, light_lines[0].highlights);

        let mono = font(MedalTheme::mono_font());
        for line in &dark_lines {
            let runs = line.to_text_runs(&mono, dark.text_primary);
            let total_len: usize = runs.iter().map(|r| r.len).sum();
            assert_eq!(total_len, line.text.len());
        }
    }

    #[test]
    fn handles_cjk_emoji_and_flat_highlight_code_boundaries() {
        let theme = MedalTheme::dark();
        let code = "// 你好世界 🚀\nlet greeting = \"こんにちは 👋\";\n";
        let lines = highlight_code_to_runs(code, "rs", true, &theme);
        assert_eq!(lines.len(), 2);

        let mono = font(MedalTheme::mono_font());
        for line in &lines {
            let mut prev_end = 0usize;
            for (range, _) in &line.highlights {
                assert!(range.start >= prev_end);
                assert!(range.start < range.end);
                assert!(range.end <= line.text.len());
                assert!(line.text.is_char_boundary(range.start));
                assert!(line.text.is_char_boundary(range.end));
                prev_end = range.end;
            }
            let runs = line.to_text_runs(&mono, theme.text_primary);
            let mut cursor = 0usize;
            for run in runs {
                cursor += run.len;
                assert!(line.text.is_char_boundary(cursor));
            }
            assert_eq!(cursor, line.text.len());
        }

        let flat = highlight_code(code, Some("rs"), true);
        assert_ne!(flat, Vec::new());
        for (range, _) in &flat {
            assert!(range.start < range.end);
            assert!(range.end <= code.len());
            assert!(code.is_char_boundary(range.start));
            assert!(code.is_char_boundary(range.end));
        }
    }

    #[test]
    fn enforces_line_and_byte_caps_without_dropping_lines() {
        let theme = MedalTheme::dark();
        let total_lines = MAX_SYNTECT_HIGHLIGHT_LINES + 15;
        let many_lines = "let x = 1;\n".repeat(total_lines);
        let highlighted = highlight_code_to_runs(&many_lines, "rs", true, &theme);

        assert_eq!(highlighted.len(), total_lines);
        assert_ne!(highlighted[0].highlights, Vec::new());
        assert_eq!(
            highlighted[MAX_SYNTECT_HIGHLIGHT_LINES].highlights,
            Vec::new()
        );

        let long_line = format!("let s = \"{}\";", "a".repeat(MAX_SYNTECT_LINE_BYTES + 64));
        let long_result = highlight_code_to_runs(&long_line, "rs", true, &theme);
        assert_eq!(long_result.len(), 1);
        assert_eq!(long_result[0].text, long_line);
        assert_eq!(long_result[0].highlights, Vec::new());
    }

    #[test]
    fn highlights_diff_fence_with_theme_tokens() {
        let theme = MedalTheme::dark();
        let diff = "--- a/foo.rs\n+++ b/foo.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n ctx\n";
        let lines = highlight_code_to_runs(diff, "diff", true, &theme);
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[2].highlights[0].1.color, Some(theme.diff_hunk_fg));
        assert_eq!(lines[3].highlights[0].1.color, Some(theme.diff_del_fg));
        assert_eq!(lines[4].highlights[0].1.color, Some(theme.diff_add_fg));
        assert_eq!(lines[5].highlights, Vec::new());
    }

    #[test]
    fn code_block_cache_reuses_arc_and_enforces_entry_and_byte_caps() {
        let dark = MedalTheme::dark();
        let light = MedalTheme::light();
        let mut cache = CodeBlockCache::with_limits(2, 64 * 1024);

        let a1 = cache.get_or_highlight("fn alpha() {}", "rs", true, &dark);
        let a2 = cache.get_or_highlight("fn alpha() {}", "rust", true, &dark);
        assert!(Arc::ptr_eq(&a1, &a2), "normalized alias hits same Arc");
        assert_eq!(cache.len(), 1);
        assert!(cache.total_bytes() > 0);

        // Theme polarity separates cache keys.
        let a_light = cache.get_or_highlight("fn alpha() {}", "rs", false, &light);
        assert!(!Arc::ptr_eq(&a1, &a_light));
        assert_eq!(cache.len(), 2);

        // Touch dark entry so light becomes LRU, then insert a third block.
        let _ = cache.get_or_highlight("fn alpha() {}", "rs", true, &dark);
        let b1 = cache.get_or_highlight("fn beta() {}", "rs", true, &dark);
        assert_eq!(cache.len(), 2);
        assert!(Arc::ptr_eq(
            &a1,
            &cache.get_or_highlight("fn alpha() {}", "rs", true, &dark)
        ));
        assert!(Arc::ptr_eq(
            &b1,
            &cache.get_or_highlight("fn beta() {}", "rs", true, &dark)
        ));

        // Strict byte budget evicts older blocks without exceeding max_bytes.
        let small_budget = estimate_highlighted_lines_bytes(&a1).saturating_add(64);
        let mut byte_cache = CodeBlockCache::with_limits(16, small_budget);
        let _ = byte_cache.get_or_highlight("fn alpha() {}", "rs", true, &dark);
        assert_eq!(byte_cache.len(), 1);
        let _ = byte_cache.get_or_highlight(
            "fn gamma_longer_identifier() { let x = 1; }",
            "rs",
            true,
            &dark,
        );
        assert!(byte_cache.total_bytes() <= small_budget);

        // Oversized single block bypasses caching cleanly without evicting existing entries.
        let before_len = byte_cache.len();
        let huge = "let line = 12345;\n".repeat(120);
        let huge_res = byte_cache.get_or_highlight(&huge, "rs", true, &dark);
        assert_eq!(huge_res.len(), 120);
        assert_eq!(byte_cache.len(), before_len);

        // Global cached helper returns identical Arc on hit (including diff fences).
        let g1 = highlight_code_to_runs_cached("let z = 9;", "rs", true, &dark);
        let g2 = highlight_code_to_runs_cached("let z = 9;", "rs", true, &dark);
        assert!(Arc::ptr_eq(&g1, &g2));
        let d1 = highlight_code_to_runs_cached("+added\n-removed", "diff", true, &dark);
        let d2 = highlight_code_to_runs_cached("+added\n-removed", "patch", true, &dark);
        assert!(Arc::ptr_eq(&d1, &d2));
    }
}
