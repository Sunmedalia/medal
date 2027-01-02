//! `@path` workspace mention detection and floating fuzzy-completion popover for the composer.

use std::ops::Range;

use gpui::{
    Context, EventEmitter, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Render, SharedString, Styled as _, Window, div, px,
};

use crate::runtime::workspace_index::WorkspaceIndexHandle;
use crate::state::types::WorkspaceFileMatch;
use crate::theme::MedalTheme;
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{BadgeTone, chrome, utf16};

/// Maximum number of fuzzy-matched workspace entries displayed in [`AtPopupView`].
pub const MAX_AT_POPUP_ITEMS: usize = 8;

/// Active `@path` mention detected around the editor caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtMentionSpan {
    /// UTF-8 byte range in the source text spanning from `@` through the end of the token
    /// (including a closing `"` if the caret is inside a closed quoted mention `@"..."`).
    pub byte_range: Range<usize>,
    /// Extracted path query (without leading `@` or quotes) up to the caret.
    pub query: String,
    /// Whether the mention started with `@"` to allow spaces inside the path.
    pub quoted: bool,
}

/// Completion payload emitted when the user accepts an item from [`AtPopupView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtMentionSelection {
    /// UTF-8 byte range in the editor buffer to replace.
    pub replace_range: Range<usize>,
    /// Formatted `@path` replacement string (`@rel/path ` or `@"path with spaces" `).
    pub replacement: String,
    /// Matched workspace file or directory metadata.
    pub matched: WorkspaceFileMatch,
}

/// Events emitted by [`AtPopupView`] to its parent composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtPopupEvent {
    /// User accepted an entry via click or keyboard.
    Selected(AtMentionSelection),
    /// User dismissed the popover without inserting a path.
    Dismissed,
}

#[derive(Debug, Clone, Copy)]
enum ActiveMentionKind {
    Bare { at_byte: usize, query_start: usize },
    Quoted { at_byte: usize, query_start: usize },
}

const fn is_cjk_token_delimiter(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '！'
            | '？'
            | '；'
            | '：'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '、'
    )
}

const fn is_cjk_ideograph(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

/// Whether `ch` may legally precede an `@path` mention (rejects emails like `user@example.com`).
const fn is_at_leading_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(ch, '(' | '[' | '{' | '"' | '\'' | '`')
        || is_cjk_token_delimiter(ch)
        || is_cjk_ideograph(ch)
}

/// Whether `ch` terminates a bare (unquoted) `@path` token.
const fn is_bare_at_terminator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '`' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | ',' | ';'
        )
        || is_cjk_token_delimiter(ch)
}

/// Detect an active `@path` mention around `cursor_byte` in `text`.
///
/// - Ignores email addresses and mid-identifier `@` tokens such as `user@example.com`.
/// - Supports both bare (`@src/foo`) and quoted (`@"path with spaces"`) mentions.
/// - Handles mid-word cursors cleanly: `query` reflects text up to the cursor while
///   `byte_range` spans the full token so accepting a completion replaces the entire mention
///   without leaving trailing fragments behind.
pub fn detect_at_mention(text: &str, cursor_byte: usize) -> Option<AtMentionSpan> {
    let cursor = utf16::clamp_char_boundary(text, cursor_byte);
    let line_start = utf16::line_start_offset(text, cursor);
    let line_end = utf16::line_end_offset(text, cursor);
    let line_before = text.get(line_start..cursor)?;
    let line_after = text.get(cursor..line_end).unwrap_or("");

    let chars: Vec<(usize, char)> = line_before.char_indices().collect();
    let mut active: Option<ActiveMentionKind> = None;
    let mut prev_char: Option<char> = None;
    let mut idx = 0usize;

    while idx < chars.len() {
        let (rel_byte, ch) = chars[idx];
        match active {
            None => {
                if ch == '@' && prev_char.is_none_or(is_at_leading_boundary) {
                    let at_byte = line_start + rel_byte;
                    if let Some(&(next_rel, '"')) = chars.get(idx + 1) {
                        active = Some(ActiveMentionKind::Quoted {
                            at_byte,
                            query_start: line_start + next_rel + '"'.len_utf8(),
                        });
                        prev_char = Some('"');
                        idx += 2;
                        continue;
                    }
                    active = Some(ActiveMentionKind::Bare {
                        at_byte,
                        query_start: at_byte + '@'.len_utf8(),
                    });
                    prev_char = Some('@');
                    idx += 1;
                    continue;
                }
                prev_char = Some(ch);
                idx += 1;
            }
            Some(ActiveMentionKind::Quoted { .. }) => {
                if ch == '"' {
                    active = None;
                }
                prev_char = Some(ch);
                idx += 1;
            }
            Some(ActiveMentionKind::Bare { .. }) => {
                if is_bare_at_terminator(ch) {
                    active = None;
                }
                prev_char = Some(ch);
                idx += 1;
            }
        }
    }

    match active? {
        ActiveMentionKind::Bare {
            at_byte,
            query_start,
        } => {
            let tail_len = line_after
                .char_indices()
                .find_map(|(rel, ch)| is_bare_at_terminator(ch).then_some(rel))
                .unwrap_or(line_after.len());
            let end_byte = cursor + tail_len;
            let query = text.get(query_start..cursor).unwrap_or("").to_owned();
            Some(AtMentionSpan {
                byte_range: at_byte..end_byte,
                query,
                quoted: false,
            })
        }
        ActiveMentionKind::Quoted {
            at_byte,
            query_start,
        } => {
            let end_byte = line_after
                .find('"')
                .map_or(cursor, |close_rel| cursor + close_rel + '"'.len_utf8());
            let query = text.get(query_start..cursor).unwrap_or("").to_owned();
            Some(AtMentionSpan {
                byte_range: at_byte..end_byte,
                query,
                quoted: true,
            })
        }
    }
}

/// Format a matched workspace path into an `@path` replacement token with trailing space.
///
/// Paths containing whitespace are wrapped in double quotes (`@"path with spaces" `).
/// Directories receive a trailing `/` before quoting/spacing (`@src/ui/ `).
pub fn format_at_replacement(relative_path: &str, is_dir: bool) -> String {
    let trimmed = relative_path.trim_start_matches('@');
    let normalized = if is_dir && !trimmed.ends_with('/') {
        format!("{trimmed}/")
    } else {
        trimmed.to_owned()
    };

    if normalized
        .chars()
        .any(|c| c.is_whitespace() || is_bare_at_terminator(c))
    {
        format!("@\"{normalized}\" ")
    } else {
        format!("@{normalized} ")
    }
}

/// Floating `@path` autocomplete popover displaying up to [`MAX_AT_POPUP_ITEMS`] workspace matches.
#[derive(Debug, Default)]
pub struct AtPopupView {
    span: Option<AtMentionSpan>,
    matches: Vec<WorkspaceFileMatch>,
    selected_index: usize,
    indexing: bool,
}

impl EventEmitter<AtPopupEvent> for AtPopupView {}

impl AtPopupView {
    /// Construct a closed, empty [`AtPopupView`].
    pub const fn new() -> Self {
        Self {
            span: None,
            matches: Vec::new(),
            selected_index: 0,
            indexing: false,
        }
    }

    /// Recompute active `@path` mention matches from `text` and `cursor_byte`.
    pub fn update_from_text(
        &mut self,
        text: &str,
        cursor_byte: usize,
        index: Option<&WorkspaceIndexHandle>,
    ) {
        let span = detect_at_mention(text, cursor_byte);
        self.update_from_span(span, index);
    }

    /// Refresh candidate matches for an already-detected [`AtMentionSpan`].
    pub fn update_from_span(
        &mut self,
        span: Option<AtMentionSpan>,
        index: Option<&WorkspaceIndexHandle>,
    ) {
        let _ = self.update_from_span_changed(span, index);
    }

    /// Refresh candidate matches and return `true` only when visible popup state changed.
    pub fn update_from_span_changed(
        &mut self,
        span: Option<AtMentionSpan>,
        index: Option<&WorkspaceIndexHandle>,
    ) -> bool {
        let Some(span) = span else {
            return self.dismiss_changed();
        };

        let Some(handle) = index else {
            return self.dismiss_changed();
        };

        let matches = handle.search(&span.query, MAX_AT_POPUP_ITEMS);
        let indexing = !handle.is_ready();
        self.set_matches_changed(Some(span), matches, indexing)
    }

    /// Directly set the popup span and candidate list (useful for unit tests and custom providers).
    pub fn set_matches(
        &mut self,
        span: Option<AtMentionSpan>,
        matches: Vec<WorkspaceFileMatch>,
        indexing: bool,
    ) {
        let _ = self.set_matches_changed(span, matches, indexing);
    }

    /// Update the popup span and candidate list, returning `true` iff any rendered field changed.
    pub fn set_matches_changed(
        &mut self,
        span: Option<AtMentionSpan>,
        mut matches: Vec<WorkspaceFileMatch>,
        indexing: bool,
    ) -> bool {
        let Some(span) = span else {
            return self.dismiss_changed();
        };

        matches.truncate(MAX_AT_POPUP_ITEMS);

        if matches.is_empty() && !indexing {
            return self.dismiss_changed();
        }

        let prev_selected_path = self
            .matches
            .get(self.selected_index)
            .map(|m| m.relative_path.clone());

        let next_selected_index = if matches.is_empty() {
            0
        } else if let Some(prev) = prev_selected_path
            && let Some(pos) = matches.iter().position(|m| m.relative_path == prev)
        {
            pos
        } else {
            self.selected_index.min(matches.len().saturating_sub(1))
        };

        let changed = self.span.as_ref() != Some(&span)
            || self.matches != matches
            || self.selected_index != next_selected_index
            || self.indexing != indexing;

        if changed {
            self.span = Some(span);
            self.matches = matches;
            self.selected_index = next_selected_index;
            self.indexing = indexing;
        }
        changed
    }

    /// Whether the popup should be rendered above the composer.
    pub fn is_open(&self) -> bool {
        self.span.is_some() && (!self.matches.is_empty() || self.indexing)
    }

    /// Whether at least one selectable workspace match is currently highlighted.
    pub fn has_selection(&self) -> bool {
        self.span.is_some() && !self.matches.is_empty()
    }

    /// Return the currently active [`AtMentionSpan`], if open.
    pub const fn active_span(&self) -> Option<&AtMentionSpan> {
        self.span.as_ref()
    }

    /// Return the current slice of up to [`MAX_AT_POPUP_ITEMS`] fuzzy matches.
    pub fn matches(&self) -> &[WorkspaceFileMatch] {
        &self.matches
    }

    /// Return the currently highlighted row index.
    pub const fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Move the keyboard highlight up by one row (wrapping to the bottom).
    pub fn select_prev(&mut self) {
        if self.matches.is_empty() {
            return;
        }
        if self.selected_index == 0 {
            self.selected_index = self.matches.len().saturating_sub(1);
        } else {
            self.selected_index -= 1;
        }
    }

    /// Move the keyboard highlight down by one row (wrapping to the top).
    pub fn select_next(&mut self) {
        if self.matches.is_empty() {
            return;
        }
        self.selected_index = (self.selected_index + 1) % self.matches.len();
    }

    /// Accept the currently highlighted match, dismiss the popup, and return its replacement span.
    pub fn accept_selected(&mut self) -> Option<AtMentionSelection> {
        self.accept_index(self.selected_index)
    }

    /// Accept the match at `index`, dismiss the popup, and return its replacement span.
    pub fn accept_index(&mut self, index: usize) -> Option<AtMentionSelection> {
        let span = self.span.as_ref()?;
        let matched = self.matches.get(index)?.clone();
        let replacement = format_at_replacement(&matched.relative_path, matched.is_dir);
        let selection = AtMentionSelection {
            replace_range: span.byte_range.clone(),
            replacement,
            matched,
        };
        self.dismiss();
        Some(selection)
    }

    /// Close the popup and clear its active mention state.
    pub fn dismiss(&mut self) {
        let _ = self.dismiss_changed();
    }

    /// Close the popup and return `true` if it previously held open mention state.
    pub fn dismiss_changed(&mut self) -> bool {
        let had_state = self.span.is_some()
            || !self.matches.is_empty()
            || self.selected_index != 0
            || self.indexing;
        if had_state {
            self.span = None;
            self.matches.clear();
            self.selected_index = 0;
            self.indexing = false;
        }
        had_state
    }

    fn render_row(
        index: usize,
        item: &WorkspaceFileMatch,
        is_selected: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let (icon_name, icon_color) = entry_kind_icon(&item.relative_path, item.is_dir, theme);
        let (file_name, parent_dir) = split_display_path(&item.relative_path, item.is_dir);
        let row_bg = if is_selected {
            theme.bg_surface_active
        } else {
            theme.bg_elevated.opacity(0.0)
        };
        let hover_bg = if is_selected {
            theme.bg_surface_active
        } else {
            theme.bg_surface_hover
        };

        div()
            .id(("at-popup-row", index))
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(MedalTheme::space_2())
            .px(px(10.0))
            .py(px(6.0))
            .rounded(MedalTheme::radius_md())
            .bg(row_bg)
            .border_l_2()
            .border_color(if is_selected {
                theme.accent
            } else {
                theme.bg_elevated.opacity(0.0)
            })
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _ev, _window, cx| {
                    cx.stop_propagation();
                    if let Some(selection) = this.accept_index(index) {
                        cx.emit(AtPopupEvent::Selected(selection));
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .child(icons::icon_sm(icon_name, icon_color))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(MedalTheme::text_sm())
                            .font_weight(if is_selected {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(theme.text_primary)
                            .child(SharedString::from(file_name)),
                    )
                    .when_some(parent_dir, |el, dir_label| {
                        el.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(MedalTheme::mono_font())
                                .text_size(MedalTheme::text_xs())
                                .text_color(theme.text_muted)
                                .child(SharedString::from(dir_label)),
                        )
                    }),
            )
    }
}

impl Render for AtPopupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.is_open() {
            return div();
        }

        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(MedalTheme::dark);

        let query_label = self.span.as_ref().map_or_else(
            || "@".to_owned(),
            |span| {
                if span.query.is_empty() {
                    "@".to_owned()
                } else {
                    format!("@{}", span.query)
                }
            },
        );

        let mut list = div().w_full().flex().flex_col().gap(px(2.0)).p(px(6.0));

        if self.matches.is_empty() {
            list = list.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("Indexing workspace files..."),
            );
        } else {
            let selected = self.selected_index;
            for (idx, item) in self.matches.iter().enumerate() {
                list = list.child(Self::render_row(idx, item, idx == selected, &theme, cx));
            }
        }

        chrome::card_shell(&theme)
            .w_full()
            .overflow_hidden()
            .border_color(theme.border_strong)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_2())
                    .px(px(10.0))
                    .py(px(6.0))
                    .bg(theme.bg_sidebar)
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(icons::icon_xs(IconName::Search, theme.text_muted))
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_secondary)
                                    .child("Mention file"),
                            )
                            .child(chrome::pill(query_label, BadgeTone::Accent, &theme)),
                    ),
            )
            .child(list)
    }
}

fn entry_kind_icon(
    relative_path: &str,
    is_dir: bool,
    theme: &MedalTheme,
) -> (IconName, gpui::Hsla) {
    if is_dir {
        return (IconName::Folder, theme.info);
    }
    let ext = std::path::Path::new(relative_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("rs") => (IconName::FileCode, theme.accent),
        Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs") => (IconName::FileCode, theme.warning),
        Some(
            "py" | "go" | "c" | "cpp" | "h" | "hpp" | "java" | "kt" | "rb" | "swift" | "sh" | "zsh",
        ) => (IconName::FileCode, theme.info),
        Some("toml" | "json" | "yaml" | "yml" | "xml" | "html" | "css" | "sql" | "ipynb") => {
            (IconName::FileCode, theme.text_secondary)
        }
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "svg") => (IconName::Image, theme.success),
        Some("md" | "txt" | "pdf") => (IconName::FileText, theme.text_secondary),
        _ => (IconName::File, theme.text_muted),
    }
}

fn split_display_path(relative_path: &str, is_dir: bool) -> (String, Option<String>) {
    let clean = relative_path.trim_end_matches('/');
    match clean.rsplit_once('/') {
        Some((parent, name)) if !name.is_empty() => {
            let title = if is_dir {
                format!("{name}/")
            } else {
                name.to_owned()
            };
            (title, Some(parent.to_owned()))
        }
        _ => {
            let title = if is_dir {
                format!("{clean}/")
            } else {
                clean.to_owned()
            };
            (title, None)
        }
    }
}

trait FluentWhenSome: Sized {
    fn when_some<T>(self, option: Option<T>, f: impl FnOnce(Self, T) -> Self) -> Self {
        match option {
            Some(value) => f(self, value),
            None => self,
        }
    }
}

impl FluentWhenSome for gpui::Div {}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn sample_match(rel: &str, is_dir: bool, score: i32) -> WorkspaceFileMatch {
        WorkspaceFileMatch {
            relative_path: rel.to_owned(),
            absolute_path: PathBuf::from(format!("/ws/{rel}")),
            is_dir,
            score,
        }
    }

    #[test]
    fn ignores_emails_and_mid_identifier_at_signs() {
        let email = "contact user@example.com for details";
        for offset in 0..=email.len() {
            assert_eq!(
                detect_at_mention(email, offset),
                None,
                "unexpected mention at offset {offset} in '{email}'"
            );
        }

        assert_eq!(detect_at_mention("user@", 5), None);
        assert_eq!(detect_at_mention("foo.bar_1@src/main.rs", 21), None);
        assert_eq!(detect_at_mention("foo@bar@baz", 11), None);
    }

    #[test]
    fn detects_bare_at_mentions_across_boundaries_and_cjk() {
        // Start of input
        let m = detect_at_mention("@", 1).expect("bare @");
        assert_eq!(m.byte_range, 0..1);
        assert_eq!(m.query, "");
        assert!(!m.quoted);

        // After whitespace
        let text = "inspect @src/ui/composer.rs";
        let m = detect_at_mention(text, text.len()).expect("bare path");
        assert_eq!(m.byte_range, 8..text.len());
        assert_eq!(m.query, "src/ui/composer.rs");
        assert!(!m.quoted);

        // Trailing space terminates bare mention
        assert_eq!(detect_at_mention("inspect @src/main.rs ", 21), None);

        // Punctuation and CJK leading boundaries
        let paren = "check (@src/lib.rs)";
        let m = detect_at_mention(paren, 18).expect("mention inside parens");
        assert_eq!(m.byte_range, 7..18);
        assert_eq!(m.query, "src/lib.rs");

        let cjk = "请检查@src/main";
        let at_start = "请检查".len();
        let m = detect_at_mention(cjk, cjk.len()).expect("cjk boundary mention");
        assert_eq!(m.byte_range, at_start..cjk.len());
        assert_eq!(m.query, "src/main");

        // Multiline: only active on the current line
        let multi = "line one @old\nline two @new";
        let m = detect_at_mention(multi, multi.len()).expect("second line mention");
        assert_eq!(&multi[m.byte_range], "@new");
        assert_eq!(m.query, "new");
        assert_eq!(detect_at_mention("line one @old\nplain", 19), None);
    }

    #[test]
    fn detects_quoted_paths_with_spaces_and_cursor_positions() {
        // Open quoted mention with spaces
        let open = "read @\"docs/my design spec";
        let m = detect_at_mention(open, open.len()).expect("open quoted mention");
        assert_eq!(m.byte_range, 5..open.len());
        assert_eq!(m.query, "docs/my design spec");
        assert!(m.quoted);

        // Closed quoted mention with cursor mid-path includes closing quote in byte_range
        let closed = "read @\"docs/my design spec.md\" please";
        let cursor = "read @\"docs/my ".len();
        let m = detect_at_mention(closed, cursor).expect("mid-quoted mention");
        assert_eq!(&closed[m.byte_range], "@\"docs/my design spec.md\"");
        assert_eq!(m.query, "docs/my ");
        assert!(m.quoted);

        // Cursor after closing quote is no longer inside mention
        let after_close = "read @\"docs/my design spec.md\"".len();
        assert_eq!(detect_at_mention(closed, after_close), None);

        // Second mention after a closed quoted mention works cleanly
        let two = "compare @\"my a.rs\" and @src/b";
        let m = detect_at_mention(two, two.len()).expect("second mention");
        assert_eq!(&two[m.byte_range], "@src/b");
        assert_eq!(m.query, "src/b");
        assert!(!m.quoted);
    }

    #[test]
    fn detects_cursor_mid_word_and_covers_full_token_span() {
        let text = "check @src/ui/composer.rs next";
        let cursor = "check @src/ui".len();
        let m = detect_at_mention(text, cursor).expect("mid-word mention");
        assert_eq!(&text[m.byte_range], "@src/ui/composer.rs");
        assert_eq!(m.query, "src/ui");
        assert!(!m.quoted);
    }

    #[test]
    fn formats_replacement_spans_for_files_spaces_and_dirs() {
        assert_eq!(format_at_replacement("src/main.rs", false), "@src/main.rs ");
        assert_eq!(
            format_at_replacement("docs/my notes.md", false),
            "@\"docs/my notes.md\" "
        );
        assert_eq!(format_at_replacement("src/ui", true), "@src/ui/ ");
        assert_eq!(
            format_at_replacement("my folder/sub dir", true),
            "@\"my folder/sub dir/\" "
        );
    }

    #[test]
    fn popup_caps_at_eight_wraps_navigation_and_returns_selection() {
        let mut popup = AtPopupView::new();
        assert!(!popup.is_open());

        let span = detect_at_mention("open @src/f", 11).expect("span");
        let items: Vec<WorkspaceFileMatch> = (0..12)
            .map(|i| sample_match(&format!("src/file_{i}.rs"), false, 100 - i))
            .collect();
        popup.set_matches(Some(span), items, false);

        assert!(popup.is_open());
        assert_eq!(popup.matches().len(), MAX_AT_POPUP_ITEMS);
        assert_eq!(popup.selected_index(), 0);

        popup.select_prev();
        assert_eq!(popup.selected_index(), MAX_AT_POPUP_ITEMS - 1);

        popup.select_next();
        assert_eq!(popup.selected_index(), 0);

        popup.select_next();
        assert_eq!(popup.selected_index(), 1);

        let selection = popup.accept_selected().expect("accepted selection");
        assert_eq!(selection.replace_range, 5..11);
        assert_eq!(selection.replacement, "@src/file_1.rs ");
        assert!(!popup.is_open());
    }
}
