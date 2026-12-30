//! 基于 `syntect` 的跨行有状态多语言源码语法高亮（支持 ANSI-256 降级与主题切换）。

use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter, ThemeSet};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

use crate::theme::ThemePalette;

const MAX_SYNTECT_HIGHLIGHT_LINES: usize = 500;
const MAX_SYNTECT_LINE_BYTES: usize = 2048;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<ThemeSet> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme_set() -> &'static ThemeSet {
    THEME_SET.get_or_init(ThemeSet::load_defaults)
}

fn resolve_syntax<'a>(ss: &'a SyntaxSet, lang: &str) -> &'a SyntaxReference {
    let norm = lang.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return ss.find_syntax_plain_text();
    }
    if let Some(syntax) = ss.find_syntax_by_token(&norm) {
        return syntax;
    }
    let alias = match norm.as_str() {
        "ts" | "tsx" | "jsx" | "mjs" | "cjs" => "js",
        "zsh" | "fish" | "dockerfile" => "sh",
        "toml" | "yml" => "yaml",
        "kt" | "kotlin" => "java",
        "py3" => "py",
        _ => "",
    };
    if !alias.is_empty()
        && let Some(syntax) = ss.find_syntax_by_token(alias)
    {
        return syntax;
    }
    ss.find_syntax_plain_text()
}

fn select_syntect_theme(ts: &ThemeSet, is_light: bool) -> Option<&syntect::highlighting::Theme> {
    let preferred = if is_light {
        ["InspiredGitHub", "Solarized (light)", "base16-ocean.light"]
    } else {
        [
            "base16-ocean.dark",
            "base16-eighties.dark",
            "base16-mocha.dark",
        ]
    };
    for name in preferred {
        if let Some(t) = ts.themes.get(name) {
            return Some(t);
        }
    }
    ts.themes.values().next()
}

#[derive(Debug, Clone)]
pub(super) struct FenceHighlighter {
    lang: String,
    pub(super) is_light: bool,
    parse_state: ParseState,
    highlight_state: HighlightState,
    lines_highlighted: usize,
}

impl FenceHighlighter {
    pub(super) fn new(lang: &str, is_light: bool) -> Option<Self> {
        let ss = syntax_set();
        let ts = theme_set();
        let syntax = resolve_syntax(ss, lang);
        let st_theme = select_syntect_theme(ts, is_light)?;
        let highlighter = Highlighter::new(st_theme);
        Some(Self {
            lang: lang.to_owned(),
            is_light,
            parse_state: ParseState::new(syntax),
            highlight_state: HighlightState::new(&highlighter, ScopeStack::new()),
            lines_highlighted: 0,
        })
    }

    pub(super) fn highlight_line(&mut self, raw: &str, theme: &ThemePalette) -> Line<'static> {
        if matches!(self.lang.as_str(), "diff" | "patch") {
            return highlight_diff_fence_line(raw, theme);
        }
        if self.lines_highlighted >= MAX_SYNTECT_HIGHLIGHT_LINES
            || raw.len() > MAX_SYNTECT_LINE_BYTES
        {
            return Line::from(Span::styled(raw.to_owned(), theme.normal));
        }
        self.lines_highlighted = self.lines_highlighted.saturating_add(1);

        let ss = syntax_set();
        let ts = theme_set();
        let Some(st_theme) = select_syntect_theme(ts, self.is_light) else {
            return Line::from(Span::styled(raw.to_owned(), theme.normal));
        };

        let mut line_nl = String::with_capacity(raw.len() + 1);
        line_nl.push_str(raw);
        line_nl.push('\n');

        let Ok(ops) = self.parse_state.parse_line(&line_nl, ss) else {
            return Line::from(Span::styled(raw.to_owned(), theme.normal));
        };
        let highlighter = Highlighter::new(st_theme);
        let mut spans = Vec::new();
        for (st, piece) in
            HighlightIterator::new(&mut self.highlight_state, &ops[..], &line_nl, &highlighter)
        {
            let text = piece.trim_end_matches(['\r', '\n']);
            if text.is_empty() {
                continue;
            }
            spans.push(Span::styled(text.to_owned(), map_syntect_style(st, theme)));
        }
        if spans.is_empty() {
            Line::from(Span::styled(raw.to_owned(), theme.normal))
        } else {
            Line::from(spans)
        }
    }
}

fn highlight_diff_fence_line(line: &str, theme: &ThemePalette) -> Line<'static> {
    let style =
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
            theme.diff_header
        } else if line.starts_with('+') {
            theme.diff_add
        } else if line.starts_with('-') {
            theme.diff_del
        } else if line.starts_with("@@") {
            theme.diff_hunk
        } else {
            theme.normal
        };
    Line::from(Span::styled(line.to_owned(), style))
}

fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

    let nearest_cube = |v: u8| -> usize {
        let mut best_idx = 0usize;
        let mut best_dist = u32::MAX;
        for (idx, &level) in CUBE.iter().enumerate() {
            let d = u32::from(v.abs_diff(level));
            if d < best_dist {
                best_dist = d;
                best_idx = idx;
            }
        }
        best_idx
    };

    let ri = nearest_cube(r);
    let gi = nearest_cube(g);
    let bi = nearest_cube(b);
    let cr = CUBE[ri];
    let cg = CUBE[gi];
    let cb = CUBE[bi];
    let cube_dist = u32::from(r.abs_diff(cr)).pow(2)
        + u32::from(g.abs_diff(cg)).pow(2)
        + u32::from(b.abs_diff(cb)).pow(2);
    let cube_idx = 16u8
        .saturating_add(u8::try_from(ri).unwrap_or(0).saturating_mul(36))
        .saturating_add(u8::try_from(gi).unwrap_or(0).saturating_mul(6))
        .saturating_add(u8::try_from(bi).unwrap_or(0));

    let gray_avg = (u32::from(r) + u32::from(g) + u32::from(b)) / 3;
    let gray_step = gray_avg.saturating_sub(8).saturating_add(5) / 10;
    let gray_step_clamped = u8::try_from(gray_step.min(23)).unwrap_or(23);
    let gv = 8u8.saturating_add(gray_step_clamped.saturating_mul(10));
    let gray_dist = u32::from(r.abs_diff(gv)).pow(2)
        + u32::from(g.abs_diff(gv)).pow(2)
        + u32::from(b.abs_diff(gv)).pow(2);

    if gray_dist < cube_dist {
        232u8.saturating_add(gray_step_clamped)
    } else {
        cube_idx
    }
}

fn map_syntect_style(st: syntect::highlighting::Style, theme: &ThemePalette) -> Style {
    let mut out = Style::default();
    if theme.use_color {
        let fg = if theme.truecolor {
            Color::Rgb(st.foreground.r, st.foreground.g, st.foreground.b)
        } else {
            Color::Indexed(rgb_to_ansi256(
                st.foreground.r,
                st.foreground.g,
                st.foreground.b,
            ))
        };
        out = out.fg(fg);
    }
    if st.font_style.contains(FontStyle::BOLD) {
        out = out.add_modifier(Modifier::BOLD);
    }
    if st.font_style.contains(FontStyle::ITALIC) {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if st.font_style.contains(FontStyle::UNDERLINE) {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    out
}

/// 面向 `ToolInspector` 等详情视图的多行 `syntect` 语法高亮（永不截断任何超长单行内容）。
pub(crate) fn highlight_lines_untruncated(
    lines: &[String],
    lang: &str,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let lang_lower = lang.to_ascii_lowercase();
    let mut hl = FenceHighlighter::new(&lang_lower, theme.is_light);
    lines
        .iter()
        .map(|raw| {
            if let Some(highlighter) = hl.as_mut() {
                highlighter.highlight_line(raw, theme)
            } else {
                Line::from(Span::styled(raw.clone(), theme.normal))
            }
        })
        .collect()
}

#[cfg(test)]
pub(super) fn highlight_code_line(line: &str, lang: &str, theme: &ThemePalette) -> Line<'static> {
    let lang_lower = lang.to_ascii_lowercase();
    if matches!(lang_lower.as_str(), "diff" | "patch") {
        return highlight_diff_fence_line(line, theme);
    }
    match FenceHighlighter::new(&lang_lower, theme.is_light) {
        Some(mut hl) => hl.highlight_line(line, theme),
        None => Line::from(Span::styled(line.to_owned(), theme.normal)),
    }
}
