//! Background-warmed `syntect` syntax highlighting engine for bare-GPUI rendering.
//!
//! Syntax and theme sets are lazily initialized inside global [`OnceLock`] cells and can be
//! prewarmed off the UI thread at startup via [`prewarm_syntax_highlighter`] so the first code
//! block renders with zero frame hitch.

use std::ops::Range;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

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

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<ThemeSet> = OnceLock::new();
static PREWARM_STARTED: AtomicBool = AtomicBool::new(false);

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

/// Highlight `code` line-by-line into GPUI [`HighlightStyle`] runs bounded to
/// [`MAX_SYNTECT_HIGHLIGHT_LINES`] lines and [`MAX_SYNTECT_LINE_BYTES`] bytes per line, using a
/// bounded process-wide cache so streaming re-parses reuse completed code blocks in O(1).
///
/// Outside tests, if [`prewarm_syntax_highlighter`] has not finished loading yet, returns plain
/// unhighlighted lines immediately instead of blocking the UI thread.
pub fn highlight_code_to_runs_cached(
    code: &str,
    lang: &str,
    is_dark: bool,
    theme: &MedalTheme,
) -> Vec<HighlightedCodeLine> {
    use std::collections::HashMap;
    use std::hash::{Hash as _, Hasher as _};
    use std::sync::Mutex;

    const MAX_CODE_BLOCK_CACHE: usize = 128;

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct CodeKey {
        hash: u64,
        len: usize,
        is_dark: bool,
    }

    struct CachedBlock {
        lang: String,
        code: String,
        lines: Vec<HighlightedCodeLine>,
        last_used: u64,
    }

    struct BlockCache {
        tick: u64,
        entries: HashMap<CodeKey, CachedBlock>,
    }

    static CODE_CACHE: OnceLock<Mutex<BlockCache>> = OnceLock::new();

    if code.is_empty() {
        return Vec::new();
    }

    let norm = normalize_lang_token(lang);
    if matches!(norm.as_str(), "diff" | "patch") {
        return highlight_diff_lines(code, theme);
    }

    if !cfg!(test) && !is_syntax_engine_ready() {
        prewarm_syntax_highlighter();
        return code
            .lines()
            .map(|raw| HighlightedCodeLine {
                text: expand_tabs(raw),
                highlights: Vec::new(),
            })
            .collect();
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    norm.hash(&mut hasher);
    code.hash(&mut hasher);
    let key = CodeKey {
        hash: hasher.finish(),
        len: code.len(),
        is_dark,
    };

    let cache = CODE_CACHE.get_or_init(|| {
        Mutex::new(BlockCache {
            tick: 0,
            entries: HashMap::with_capacity(MAX_CODE_BLOCK_CACHE),
        })
    });
    if let Ok(mut guard) = cache.lock() {
        guard.tick = guard.tick.wrapping_add(1);
        let now = guard.tick;
        if let Some(hit) = guard.entries.get_mut(&key)
            && hit.lang == norm
            && hit.code == code
        {
            hit.last_used = now;
            return hit.lines.clone();
        }
    }

    let lines = highlight_code_to_runs(code, lang, is_dark, theme);
    if let Ok(mut guard) = cache.lock() {
        guard.tick = guard.tick.wrapping_add(1);
        let now = guard.tick;
        if guard.entries.len() >= MAX_CODE_BLOCK_CACHE
            && !guard.entries.contains_key(&key)
            && let Some(evict) = guard
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| *k)
        {
            guard.entries.remove(&evict);
        }
        guard.entries.insert(
            key,
            CachedBlock {
                lang: norm,
                code: code.to_owned(),
                lines: lines.clone(),
                last_used: now,
            },
        );
    }
    lines
}

/// Highlight `code` line-by-line into GPUI [`HighlightStyle`] runs bounded to
/// [`MAX_SYNTECT_HIGHLIGHT_LINES`] lines and [`MAX_SYNTECT_LINE_BYTES`] bytes per line.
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

    let ss = syntax_set();
    let ts = theme_set();
    let preferred = (theme.is_dark == is_dark).then_some(theme.syntect_theme_name());
    let Some(st_theme) = select_syntect_theme(ts, is_dark, preferred) else {
        return code
            .lines()
            .map(|raw| HighlightedCodeLine {
                text: expand_tabs(raw),
                highlights: Vec::new(),
            })
            .collect();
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
}
