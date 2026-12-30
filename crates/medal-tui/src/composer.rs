//! 多行交互式输入框编辑器与可复用单行编辑控件：
//! 扩展字素簇安全编辑（Emoji/ZWJ/组合字符）、词边界跳转、Bracketed Paste 原子胶囊、
//! 布局缓存与 IME 光标锚定。

use std::cell::RefCell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_segmentation::UnicodeSegmentation;

use crate::theme::ThemePalette;
use crate::wrap::{display_width, grapheme_display_width};

const PASTE_COLLAPSE_MIN_LINES: usize = 6;
const PASTE_COLLAPSE_MIN_BYTES: usize = 400;
const MAX_HISTORY_ENTRIES: usize = 500;

/// 返回 `text[..cursor]` 左侧上一个扩展字素簇的起始字节偏移。
pub fn prev_grapheme_boundary(text: &str, cursor: usize) -> usize {
    let clamped = clamp_to_char_boundary(text, cursor);
    text[..clamped]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(idx, _)| idx)
}

/// 返回 `text[cursor..]` 右侧下一个扩展字素簇的结束字节偏移。
pub fn next_grapheme_boundary(text: &str, cursor: usize) -> usize {
    let clamped = clamp_to_char_boundary(text, cursor);
    text[clamped..]
        .grapheme_indices(true)
        .next()
        .map_or(text.len(), |(_, g)| clamped.saturating_add(g.len()))
}

fn clamp_to_char_boundary(text: &str, byte_idx: usize) -> usize {
    let mut pos = byte_idx.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn grapheme_is_whitespace(g: &str) -> bool {
    g.chars().all(char::is_whitespace)
}

fn word_left_boundary(text: &str, cursor: usize) -> usize {
    let clamped = clamp_to_char_boundary(text, cursor);
    let mut idx = clamped;
    let mut seen_word = false;
    for (pos, g) in text[..clamped].grapheme_indices(true).rev() {
        if grapheme_is_whitespace(g) {
            if seen_word {
                break;
            }
        } else {
            seen_word = true;
        }
        idx = pos;
    }
    idx
}

fn word_right_boundary(text: &str, cursor: usize) -> usize {
    let clamped = clamp_to_char_boundary(text, cursor);
    let after = &text[clamped..];
    let mut seen_word = false;
    for (pos, g) in after.grapheme_indices(true) {
        if grapheme_is_whitespace(g) {
            if seen_word {
                return clamped.saturating_add(pos);
            }
        } else {
            seen_word = true;
        }
    }
    text.len()
}

/// 可复用的单行文本输入控件（供全部浮窗过滤框、搜索框、表单输入框与行内编辑器复用）。
///
/// 支持扩展字素簇安全光标移动（`Left`/`Right`/`Home`/`End`/`Ctrl+A`/`Ctrl+E`）、
/// 按词跳转（`Ctrl+Left`/`Ctrl+Right`/`Alt+B`/`Alt+F`）、行内任意位置插入与删除
/// （`Backspace`/`Delete`/`Ctrl+W`/`Ctrl+U`/`Ctrl+K`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SingleLineInput {
    text: String,
    cursor: usize,
}

impl SingleLineInput {
    /// 创建空单行输入框。
    pub fn new() -> Self {
        Self::default()
    }

    /// 以初始文本构造单行输入框并将光标置于末尾。
    pub fn with_text(value: impl Into<String>) -> Self {
        let text = value.into();
        let cursor = text.len();
        Self { text, cursor }
    }

    /// 返回当前缓冲文本。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 返回当前光标字节偏移。
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// 清空文本并归零光标。
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    /// 整体替换文本并将光标移至末尾。
    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.cursor = self.text.len();
    }

    /// 计算光标前的终端显示列宽（用于硬件光标定位）。
    pub fn cursor_display_col(&self) -> usize {
        Self::cursor_col(&self.text, self.cursor)
    }

    /// 处理单行编辑按键；若按键已被消费返回 `true`。
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        Self::edit_key(&mut self.text, &mut self.cursor, key)
    }

    /// 处理单行粘贴（清理换行与制表符后在光标处插入）。
    pub fn handle_paste(&mut self, raw: &str) {
        Self::paste_into(&mut self.text, &mut self.cursor, raw);
    }

    /// 对外部持有的 `(String, cursor)` 对执行统一单行编辑按键处理，返回是否消费该按键。
    pub fn edit_key(text: &mut String, cursor: &mut usize, key: KeyEvent) -> bool {
        *cursor = clamp_to_char_boundary(text, *cursor);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Left if ctrl || alt => {
                *cursor = word_left_boundary(text, *cursor);
                true
            }
            KeyCode::Right if ctrl || alt => {
                *cursor = word_right_boundary(text, *cursor);
                true
            }
            KeyCode::Char('b') if alt => {
                *cursor = word_left_boundary(text, *cursor);
                true
            }
            KeyCode::Char('f') if alt => {
                *cursor = word_right_boundary(text, *cursor);
                true
            }
            KeyCode::Left => {
                *cursor = prev_grapheme_boundary(text, *cursor);
                true
            }
            KeyCode::Right => {
                *cursor = next_grapheme_boundary(text, *cursor);
                true
            }
            KeyCode::Home => {
                *cursor = 0;
                true
            }
            KeyCode::End => {
                *cursor = text.len();
                true
            }
            KeyCode::Char('a') if ctrl => {
                *cursor = 0;
                true
            }
            KeyCode::Char('e') if ctrl => {
                *cursor = text.len();
                true
            }
            KeyCode::Char('u') if ctrl => {
                if *cursor > 0 {
                    text.replace_range(..*cursor, "");
                    *cursor = 0;
                }
                true
            }
            KeyCode::Char('k') if ctrl => {
                if *cursor < text.len() {
                    text.truncate(*cursor);
                }
                true
            }
            KeyCode::Char('w') if ctrl => {
                let start = word_left_boundary(text, *cursor);
                if start < *cursor {
                    text.replace_range(start..*cursor, "");
                    *cursor = start;
                }
                true
            }
            KeyCode::Backspace if alt => {
                let start = word_left_boundary(text, *cursor);
                if start < *cursor {
                    text.replace_range(start..*cursor, "");
                    *cursor = start;
                }
                true
            }
            KeyCode::Backspace => {
                if *cursor > 0 {
                    let prev = prev_grapheme_boundary(text, *cursor);
                    text.replace_range(prev..*cursor, "");
                    *cursor = prev;
                }
                true
            }
            KeyCode::Delete => {
                if *cursor < text.len() {
                    let next = next_grapheme_boundary(text, *cursor);
                    text.replace_range(*cursor..next, "");
                }
                true
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                text.insert(*cursor, c);
                *cursor = cursor.saturating_add(c.len_utf8());
                true
            }
            _ => false,
        }
    }

    /// 将单行清理后的粘贴文本插入 `(text, cursor)` 的当前光标位置。
    pub fn paste_into(text: &mut String, cursor: &mut usize, raw: &str) {
        let cleaned: String = raw
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            return;
        }
        *cursor = clamp_to_char_boundary(text, *cursor);
        text.insert_str(*cursor, trimmed);
        *cursor = cursor.saturating_add(trimmed.len());
    }

    /// 返回 `text[..cursor]` 的终端显示列宽（自动对齐有效边界）。
    pub fn cursor_col(text: &str, cursor: usize) -> usize {
        let pos = clamp_to_char_boundary(text, cursor);
        display_width(&text[..pos])
    }
}

/// 折叠大段粘贴文本的占位胶囊记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteSnippet {
    /// 胶囊序号。
    pub id: usize,
    /// 在编辑缓冲区展示的占位文本（如 `[Pasted #1 · 18 lines]`）。
    pub placeholder: String,
    /// 原始完整粘贴文本。
    pub content: String,
}

/// `Ctrl+R` 历史增量反向搜索状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseSearchState {
    /// 搜索关键字。
    pub query: String,
    /// 命中的历史记录索引列表（从新到旧）。
    pub matches: Vec<usize>,
    /// 当前选中偏移。
    pub selected: usize,
}

/// 渲染输入编辑器所需的外部上下文状态。
#[derive(Debug, Clone, Copy)]
pub struct ComposerRenderCtx<'a> {
    /// 当前是否处于 Turn / 压缩运行中（提示语转为 `↳ steer`）。
    pub busy: bool,
    /// 当前模型的 Provider 凭据是否已配置就绪。
    pub provider_ready: bool,
    /// 当前斜杠命令内联参数提示（灰字占位，如 `"[focus]"`）。
    pub inline_hint: Option<&'a str>,
    /// 临时复制反馈提示（显示在输入区顶部边框右侧）。
    pub copy_notice: Option<&'a str>,
}

#[derive(Debug, Clone)]
struct CachedVisualLayout {
    revision: u64,
    cursor: usize,
    inner_width: u16,
    layout: VisualLayout,
}

/// 多行交互输入编辑器状态机。
#[derive(Debug, Clone)]
pub struct ComposerState {
    text: String,
    cursor: usize,
    text_revision: u64,
    layout_cache: RefCell<Option<CachedVisualLayout>>,
    sticky_col: Option<usize>,
    pastes: Vec<PasteSnippet>,
    next_paste_id: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    history_draft: String,
    history_draft_pastes: Vec<PasteSnippet>,
    reverse_search: Option<ReverseSearchState>,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ComposerState {
    /// 创建空输入编辑器。
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            text_revision: 0,
            layout_cache: RefCell::new(None),
            sticky_col: None,
            pastes: Vec::new(),
            next_paste_id: 1,
            history: Vec::new(),
            history_idx: None,
            history_draft: String::new(),
            history_draft_pastes: Vec::new(),
            reverse_search: None,
        }
    }

    /// 计算输入区域可用正文列宽（与 `desired_height`、`render` 及按键移动统一对齐）。
    pub const fn inner_width_for(total_width: u16) -> u16 {
        let w = total_width.saturating_sub(6);
        if w < 1 { 1 } else { w }
    }

    fn bump_revision(&mut self) {
        self.text_revision = self.text_revision.wrapping_add(1);
    }

    /// 返回当前缓冲原文（含粘贴占位标记）。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 返回当前光标字节偏移。
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// 缓冲区是否为空。
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// 当前输入是否以 `!` 开头（本地 Shell 逃逸模式）。
    pub fn is_shell_mode(&self) -> bool {
        self.text.trim_start().starts_with('!')
    }

    /// 是否正在进行 `Ctrl+R` 历史反向搜索。
    pub const fn is_reverse_searching(&self) -> bool {
        self.reverse_search.is_some()
    }

    /// 清空当前编辑缓冲区及临时粘贴胶囊。
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.bump_revision();
        self.sticky_col = None;
        self.pastes.clear();
        self.history_idx = None;
        self.history_draft.clear();
        self.history_draft_pastes.clear();
        self.reverse_search = None;
    }

    /// 以指定文本整体替换缓冲区并将光标置于末尾。
    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.cursor = self.text.len();
        self.bump_revision();
        self.sticky_col = None;
        self.pastes.clear();
        self.history_idx = None;
        self.history_draft.clear();
        self.history_draft_pastes.clear();
    }

    /// 替换字节区间 `[start..end]` 为新文本并将光标移至插入尾部。
    pub fn replace_range(&mut self, start: usize, end: usize, replacement: &str) {
        let s = start.min(self.text.len());
        let e = end.clamp(s, self.text.len());
        if !self.text.is_char_boundary(s) || !self.text.is_char_boundary(e) {
            return;
        }
        self.text.replace_range(s..e, replacement);
        self.cursor = s.saturating_add(replacement.len());
        self.bump_revision();
        self.sticky_col = None;
        self.prune_orphaned_pastes();
    }

    /// 批量加载持久化历史记录。
    pub fn set_history(&mut self, items: Vec<String>) {
        self.history = items;
        if self.history.len() > MAX_HISTORY_ENTRIES {
            let drop_count = self.history.len() - MAX_HISTORY_ENTRIES;
            self.history.drain(..drop_count);
        }
        self.history_idx = None;
    }

    /// 返回当前历史记录切片（供退出时持久化）。
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// 将已提交文本记入去重历史栈。
    pub fn push_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().is_some_and(|prev| prev == trimmed) {
            return;
        }
        self.history.push(trimmed.to_owned());
        if self.history.len() > MAX_HISTORY_ENTRIES {
            self.history.remove(0);
        }
    }

    /// 插入单个字符（若光标意外落入粘贴胶囊内则自动跳至胶囊末尾以保护占位符）。
    pub fn insert_char(&mut self, ch: char) {
        self.exit_history_browse();
        if let Some((_, end)) = self.find_paste_span_strictly_containing(self.cursor) {
            self.cursor = end;
        }
        self.text.insert(self.cursor, ch);
        self.cursor = self.cursor.saturating_add(ch.len_utf8());
        self.bump_revision();
        self.sticky_col = None;
    }

    /// 插入换行符。
    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    /// 处理终端 Bracketed Paste：大块文本自动折叠为胶囊标记，提交时无损展开。
    pub fn handle_paste(&mut self, raw: &str) {
        self.exit_history_browse();
        if let Some((_, end)) = self.find_paste_span_strictly_containing(self.cursor) {
            self.cursor = end;
        }
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }
        let line_count = normalized.lines().count().max(1);
        if line_count >= PASTE_COLLAPSE_MIN_LINES || normalized.len() >= PASTE_COLLAPSE_MIN_BYTES {
            let id = self.next_paste_id;
            self.next_paste_id = self.next_paste_id.saturating_add(1);
            let placeholder = format!("[Pasted #{id} · {line_count} lines]");
            self.text.insert_str(self.cursor, &placeholder);
            self.cursor = self.cursor.saturating_add(placeholder.len());
            self.pastes.push(PasteSnippet {
                id,
                placeholder,
                content: normalized,
            });
        } else {
            self.text.insert_str(self.cursor, &normalized);
            self.cursor = self.cursor.saturating_add(normalized.len());
        }
        self.bump_revision();
        self.sticky_col = None;
    }

    /// 判断光标紧邻前方是否有奇数个连续反斜杠（用于 `Enter` 行尾续行）。
    pub fn has_odd_trailing_backslashes_at_cursor(&self) -> bool {
        let prefix = &self.text[..self.cursor.min(self.text.len())];
        let bs = prefix.chars().rev().take_while(|&c| c == '\\').count();
        bs % 2 == 1
    }

    /// 非破坏性地返回展开全部粘贴胶囊占位符后的完整编辑文本（供 `$EDITOR` 草稿导出等使用）。
    pub fn expanded_text(&self) -> String {
        expand_paste_placeholders(&self.text, &self.pastes)
    }

    /// 取出并展开折叠胶囊后的完整提交文本，同时清空编辑器。
    ///
    /// 仅在整体为空白时返回空串；否则仅剥离前导空行与尾部空白，完整保留首行代码缩进。
    pub fn take_submission(&mut self) -> String {
        let raw = std::mem::take(&mut self.text);
        let pastes = std::mem::take(&mut self.pastes);
        let expanded = expand_paste_placeholders(&raw, &pastes);
        self.cursor = 0;
        self.bump_revision();
        self.sticky_col = None;
        self.history_idx = None;
        self.history_draft.clear();
        self.history_draft_pastes.clear();
        self.reverse_search = None;
        finalize_submission(&expanded)
    }

    /// 删除光标前一个扩展字素簇（若紧邻或位于粘贴胶囊内，则整颗删除胶囊）。
    pub fn backspace(&mut self) {
        self.exit_history_browse();
        if self.cursor == 0 {
            return;
        }
        if let Some((start, end)) = self.find_paste_span_touching(self.cursor, true) {
            self.text.replace_range(start..end, "");
            self.cursor = start;
            self.bump_revision();
            self.prune_orphaned_pastes();
            self.sticky_col = None;
            return;
        }
        let prev_idx = prev_grapheme_boundary(&self.text, self.cursor);
        if prev_idx < self.cursor {
            self.text.replace_range(prev_idx..self.cursor, "");
            self.cursor = prev_idx;
            self.bump_revision();
            self.sticky_col = None;
        }
    }

    /// 删除光标后一个扩展字素簇（若触摸粘贴胶囊则整颗删除）。
    pub fn delete(&mut self) {
        self.exit_history_browse();
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some((start, end)) = self.find_paste_span_touching(self.cursor, false) {
            self.text.replace_range(start..end, "");
            self.cursor = start;
            self.bump_revision();
            self.prune_orphaned_pastes();
            self.sticky_col = None;
            return;
        }
        let next = next_grapheme_boundary(&self.text, self.cursor);
        if next > self.cursor {
            self.text.replace_range(self.cursor..next, "");
            self.bump_revision();
            self.sticky_col = None;
        }
    }

    /// 左移一个扩展字素簇（遇到粘贴胶囊时整体原子跳过）。
    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((start, _)) = self.find_paste_span_touching(self.cursor, true) {
            self.cursor = start;
            self.sticky_col = None;
            return;
        }
        let prev_idx = prev_grapheme_boundary(&self.text, self.cursor);
        self.cursor = self
            .find_paste_span_strictly_containing(prev_idx)
            .map_or(prev_idx, |(start, _)| start);
        self.sticky_col = None;
    }

    /// 右移一个扩展字素簇（遇到粘贴胶囊时整体原子跳过）。
    pub fn move_right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some((_, end)) = self.find_paste_span_touching(self.cursor, false) {
            self.cursor = end;
            self.sticky_col = None;
            return;
        }
        let next = next_grapheme_boundary(&self.text, self.cursor);
        self.cursor = self
            .find_paste_span_strictly_containing(next)
            .map_or(next, |(_, end)| end);
        self.sticky_col = None;
    }

    /// 移动到当前逻辑行首。
    pub fn move_home(&mut self) {
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |idx| idx + 1);
        self.cursor = line_start;
        self.sticky_col = None;
    }

    /// 移动到当前逻辑行尾。
    pub fn move_end(&mut self) {
        let line_end = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |rel| self.cursor + rel);
        self.cursor = line_end;
        self.sticky_col = None;
    }

    /// 向左按词移动（`Ctrl+Left` / `Alt+B` / `Alt+Left`），原子跳过粘贴胶囊。
    pub fn move_word_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((start, _)) = self.find_paste_span_touching(self.cursor, true) {
            self.cursor = start;
            self.sticky_col = None;
            return;
        }
        let mut target = word_left_boundary(&self.text, self.cursor);
        if let Some((start, _)) = self.find_paste_span_strictly_containing(target) {
            target = start;
        }
        self.cursor = target;
        self.sticky_col = None;
    }

    /// 向右按词移动（`Ctrl+Right` / `Alt+F` / `Alt+Right`），原子跳过粘贴胶囊。
    pub fn move_word_right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some((_, end)) = self.find_paste_span_touching(self.cursor, false) {
            self.cursor = end;
            self.sticky_col = None;
            return;
        }
        let mut target = word_right_boundary(&self.text, self.cursor);
        if let Some((_, end)) = self.find_paste_span_strictly_containing(target) {
            target = end;
        }
        self.cursor = target;
        self.sticky_col = None;
    }

    /// 删除光标前一个词（`Ctrl+W` / `Alt+Backspace`），若触及粘贴胶囊则完整删除。
    pub fn delete_word_backward(&mut self) {
        self.exit_history_browse();
        let old = self.cursor;
        self.move_word_left();
        if self.cursor < old {
            let (del_start, del_end) = self.expand_range_to_whole_pastes(self.cursor, old);
            self.text.replace_range(del_start..del_end, "");
            self.cursor = del_start;
            self.bump_revision();
            self.prune_orphaned_pastes();
        }
    }

    /// 清除当前逻辑行从光标到行尾内容（`Ctrl+K`）。
    pub fn kill_to_end(&mut self) {
        self.exit_history_browse();
        let line_end = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |rel| self.cursor + rel);
        if line_end > self.cursor {
            let (del_start, del_end) = self.expand_range_to_whole_pastes(self.cursor, line_end);
            self.text.replace_range(del_start..del_end, "");
            self.cursor = del_start;
            self.bump_revision();
            self.prune_orphaned_pastes();
        } else if self.cursor < self.text.len() && self.text[self.cursor..].starts_with('\n') {
            self.text.replace_range(self.cursor..=self.cursor, "");
            self.bump_revision();
        }
        self.sticky_col = None;
    }

    /// 清除当前逻辑行从行首到光标内容（`Ctrl+U`）。
    pub fn kill_to_start(&mut self) {
        self.exit_history_browse();
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |idx| idx + 1);
        if self.cursor > line_start {
            let (del_start, del_end) = self.expand_range_to_whole_pastes(line_start, self.cursor);
            self.text.replace_range(del_start..del_end, "");
            self.cursor = del_start;
            self.bump_revision();
            self.prune_orphaned_pastes();
        }
        self.sticky_col = None;
    }

    /// 在折行后的视觉行中上移光标；若已在首行返回 `false`。
    pub fn move_up(&mut self, inner_width: u16) -> bool {
        let layout = self.cached_visual_layout(inner_width);
        if layout.cursor_row == 0 {
            return false;
        }
        let target_col = self.sticky_col.unwrap_or(layout.cursor_col);
        self.sticky_col = Some(target_col);
        let prev_row = &layout.rows[layout.cursor_row - 1];
        let raw_offset = byte_offset_for_col(&self.text, prev_row, target_col);
        self.cursor = self.snap_out_of_paste(raw_offset);
        true
    }

    /// 在折行后的视觉行中下移光标；若已在末行返回 `false`。
    pub fn move_down(&mut self, inner_width: u16) -> bool {
        let layout = self.cached_visual_layout(inner_width);
        if layout.cursor_row + 1 >= layout.rows.len() {
            return false;
        }
        let target_col = self.sticky_col.unwrap_or(layout.cursor_col);
        self.sticky_col = Some(target_col);
        let next_row = &layout.rows[layout.cursor_row + 1];
        let raw_offset = byte_offset_for_col(&self.text, next_row, target_col);
        self.cursor = self.snap_out_of_paste(raw_offset);
        true
    }

    /// 向上浏览上一条输入历史（保留当前草稿及粘贴胶囊）。
    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_idx {
            None => {
                self.history_draft.clone_from(&self.text);
                self.history_draft_pastes.clone_from(&self.pastes);
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(idx) => idx - 1,
        };
        self.history_idx = Some(next_idx);
        self.text = self.history[next_idx].clone();
        self.cursor = self.text.len();
        self.bump_revision();
        self.pastes.clear();
        self.sticky_col = None;
    }

    /// 向下浏览下一条输入历史，越过末尾时恢复先前草稿及粘贴胶囊。
    pub fn history_next(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 < self.history.len() {
            let next = idx + 1;
            self.history_idx = Some(next);
            self.text = self.history[next].clone();
            self.cursor = self.text.len();
            self.pastes.clear();
        } else {
            self.history_idx = None;
            self.text = std::mem::take(&mut self.history_draft);
            self.pastes = std::mem::take(&mut self.history_draft_pastes);
            self.cursor = self.text.len();
        }
        self.bump_revision();
        self.sticky_col = None;
    }

    /// 启动 `Ctrl+R` 历史反向增量搜索。
    pub fn start_reverse_search(&mut self) {
        let mut rs = ReverseSearchState {
            query: String::new(),
            matches: Vec::new(),
            selected: 0,
        };
        recompute_search_matches(&self.history, &mut rs);
        self.reverse_search = Some(rs);
    }

    /// 处理 `Ctrl+R` 搜索激活期间的按键；返回 `true` 表示事件已消费。
    pub fn handle_reverse_search_key(&mut self, key: KeyEvent) -> bool {
        let Some(mut rs) = self.reverse_search.take() else {
            return false;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('c')
                if key.code == KeyCode::Esc || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                // 取消搜索并保持原文本不变
                return true;
            }
            KeyCode::Enter => {
                if let Some(&hist_idx) = rs.matches.get(rs.selected)
                    && let Some(chosen) = self.history.get(hist_idx)
                {
                    self.set_text(chosen.clone());
                }
                return true;
            }
            KeyCode::Char('r')
                if key.modifiers.contains(KeyModifiers::CONTROL) && !rs.matches.is_empty() =>
            {
                rs.selected = (rs.selected + 1) % rs.matches.len();
            }
            KeyCode::Up if !rs.matches.is_empty() => {
                rs.selected = (rs.selected + 1) % rs.matches.len();
            }
            KeyCode::Down if !rs.matches.is_empty() => {
                rs.selected = rs.selected.checked_sub(1).unwrap_or(rs.matches.len() - 1);
            }
            KeyCode::Backspace => {
                let prev = prev_grapheme_boundary(&rs.query, rs.query.len());
                rs.query.truncate(prev);
                recompute_search_matches(&self.history, &mut rs);
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                rs.query.push(c);
                recompute_search_matches(&self.history, &mut rs);
            }
            _ => {}
        }
        self.reverse_search = Some(rs);
        true
    }

    /// 处理多行文本编辑按键；未识别的组合键返回 `false` 交由上层调度。
    pub fn handle_edit_key(&mut self, key: KeyEvent, inner_width: u16) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        match key.code {
            KeyCode::Enter if shift || alt => {
                self.insert_newline();
                true
            }
            KeyCode::Char('j') if ctrl => {
                self.insert_newline();
                true
            }
            KeyCode::Char('a') if ctrl => {
                self.move_home();
                true
            }
            KeyCode::Char('e') if ctrl => {
                self.move_end();
                true
            }
            KeyCode::Char('u') if ctrl => {
                self.kill_to_start();
                true
            }
            KeyCode::Char('k') if ctrl => {
                self.kill_to_end();
                true
            }
            KeyCode::Char('w') if ctrl => {
                self.delete_word_backward();
                true
            }
            KeyCode::Left if ctrl || alt => {
                self.move_word_left();
                true
            }
            KeyCode::Right if ctrl || alt => {
                self.move_word_right();
                true
            }
            KeyCode::Char('b') if alt => {
                self.move_word_left();
                true
            }
            KeyCode::Char('f') if alt => {
                self.move_word_right();
                true
            }
            KeyCode::Backspace if alt => {
                self.delete_word_backward();
                true
            }
            KeyCode::Backspace => {
                self.backspace();
                true
            }
            KeyCode::Delete => {
                self.delete();
                true
            }
            KeyCode::Left => {
                self.move_left();
                true
            }
            KeyCode::Right => {
                self.move_right();
                true
            }
            KeyCode::Home => {
                self.move_home();
                true
            }
            KeyCode::End => {
                self.move_end();
                true
            }
            KeyCode::Up => {
                if !self.move_up(inner_width) {
                    self.history_prev();
                }
                true
            }
            KeyCode::Down => {
                if !self.move_down(inner_width) {
                    self.history_next();
                }
                true
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c);
                true
            }
            _ => false,
        }
    }

    fn cached_visual_layout(&self, inner_width: u16) -> VisualLayout {
        let w = inner_width.max(1);
        if let Some(cached) = self.layout_cache.borrow().as_ref()
            && cached.revision == self.text_revision
            && cached.cursor == self.cursor
            && cached.inner_width == w
        {
            return cached.layout.clone();
        }
        let layout = compute_visual_layout(&self.text, self.cursor, w);
        *self.layout_cache.borrow_mut() = Some(CachedVisualLayout {
            revision: self.text_revision,
            cursor: self.cursor,
            inner_width: w,
            layout: layout.clone(),
        });
        layout
    }

    /// 计算多行输入框所需的动态高度（包含上下边框与可选搜索行，复用内部视觉布局缓存）。
    pub fn desired_height(&self, total_width: u16, max_height: u16) -> u16 {
        let inner_w = if max_height < 3 {
            total_width.saturating_sub(2).max(1)
        } else {
            Self::inner_width_for(total_width)
        };
        let layout = self.cached_visual_layout(inner_w);
        let extra = u16::from(self.reverse_search.is_some());
        let rows = u16::try_from(layout.rows.len()).unwrap_or(u16::MAX);
        if max_height < 3 {
            rows.saturating_add(extra).clamp(1, max_height.max(1))
        } else {
            rows.saturating_add(2)
                .saturating_add(extra)
                .clamp(3, max_height)
        }
    }

    /// 渲染带柔和灰白圆角细边框与上下文高亮的多行输入框（极矮终端自动退化为无边框模式），并返回相对视口起点的硬件光标位置。
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        ctx: ComposerRenderCtx<'_>,
    ) -> Option<(u16, u16)> {
        if area.width < 4 || area.height == 0 {
            return None;
        }
        if area.height < 3 || area.width < 7 {
            return Some(self.render_borderless_compact(area, buf, theme, ctx));
        }
        let border_style = theme.composer_border;
        let box_w = usize::from(area.width);
        let inner_w = Self::inner_width_for(area.width);
        let layout = self.cached_visual_layout(inner_w);

        render_composer_top_border(
            area,
            buf,
            box_w,
            self.is_shell_mode(),
            layout.rows.len(),
            ctx.copy_notice,
            border_style,
            theme,
        );

        let search_rows = u16::from(self.reverse_search.is_some());
        let visible_rows = usize::from(area.height.saturating_sub(2).saturating_sub(search_rows));
        let scroll_row = if layout.cursor_row >= visible_rows && visible_rows > 0 {
            layout.cursor_row + 1 - visible_rows
        } else {
            0
        };

        self.render_body_rows(
            area,
            buf,
            theme,
            ctx,
            border_style,
            inner_w,
            &layout,
            visible_rows,
            scroll_row,
        );

        let search_cursor = self.reverse_search.as_ref().map(|rs| {
            let search_y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(visible_rows).unwrap_or(0));
            self.render_reverse_search_row(
                rs,
                Rect::new(area.x, search_y, area.width, 1),
                buf,
                theme,
                border_style,
                box_w,
            )
        });

        let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));
        Line::from(Span::styled(
            format!("╰{}╯", "─".repeat(box_w.saturating_sub(2))),
            border_style,
        ))
        .render(Rect::new(area.x, bottom_y, area.width, 1), buf);

        if let Some(pos) = search_cursor {
            return Some(pos);
        }

        let rel_row = layout.cursor_row.saturating_sub(scroll_row);
        let cursor_y = area
            .y
            .saturating_add(1)
            .saturating_add(u16::try_from(rel_row).unwrap_or(0));
        let max_cx = area.x.saturating_add(area.width.saturating_sub(2));
        let cursor_x = area
            .x
            .saturating_add(4)
            .saturating_add(u16::try_from(layout.cursor_col).unwrap_or(0))
            .min(max_cx);
        Some((cursor_x, cursor_y))
    }

    fn render_borderless_compact(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        ctx: ComposerRenderCtx<'_>,
    ) -> (u16, u16) {
        let inner_w = area.width.saturating_sub(2).max(1);
        let layout = compute_visual_layout(&self.text, self.cursor, inner_w);
        let search_rows = usize::from(self.reverse_search.is_some() && area.height >= 2);
        let visible_rows = usize::from(area.height).saturating_sub(search_rows);
        let scroll_row = if layout.cursor_row >= visible_rows && visible_rows > 0 {
            layout.cursor_row + 1 - visible_rows
        } else {
            0
        };
        let prompt_glyph = if self.is_shell_mode() {
            Span::styled("! ", theme.shell_accent)
        } else if ctx.busy {
            Span::styled("↳ ", theme.accent)
        } else {
            Span::styled("❯ ", theme.user_bar)
        };
        if area.height == 1
            && let Some(rs) = &self.reverse_search
        {
            return self.render_reverse_search_row(
                rs,
                area,
                buf,
                theme,
                theme.composer_border,
                usize::from(area.width),
            );
        }
        for idx in 0..visible_rows {
            let row_y = area.y.saturating_add(u16::try_from(idx).unwrap_or(0));
            let visual_idx = scroll_row + idx;
            let pfx = if visual_idx == 0 {
                prompt_glyph.clone()
            } else {
                Span::raw("  ")
            };
            let mut spans = vec![pfx];
            if let Some(vrow) = layout.rows.get(visual_idx)
                && !self.text.is_empty()
            {
                spans.extend(style_composer_slice(
                    &self.text,
                    vrow.start,
                    vrow.end,
                    &self.pastes,
                    theme,
                ));
            } else if visual_idx == 0 && self.text.is_empty() {
                let placeholder = if let Some(msg) = ctx.copy_notice {
                    format!("✓ {msg}")
                } else if ctx.busy {
                    "Steer this turn…".to_owned()
                } else if !ctx.provider_ready {
                    "Press Enter to connect".to_owned()
                } else {
                    "Message medal…".to_owned()
                };
                let clipped =
                    crate::wrap::truncate_str_to_width(&placeholder, usize::from(inner_w));
                spans.push(Span::styled(clipped, theme.dim));
            }
            Line::from(spans).render(Rect::new(area.x, row_y, area.width, 1), buf);
        }
        if search_rows > 0
            && let Some(rs) = &self.reverse_search
        {
            let sy = area
                .y
                .saturating_add(u16::try_from(visible_rows).unwrap_or(0));
            return self.render_reverse_search_row(
                rs,
                Rect::new(area.x, sy, area.width, 1),
                buf,
                theme,
                theme.composer_border,
                usize::from(area.width),
            );
        }
        let rel_row = layout.cursor_row.saturating_sub(scroll_row);
        let cy = area
            .y
            .saturating_add(u16::try_from(rel_row).unwrap_or(0))
            .min(area.y.saturating_add(area.height.saturating_sub(1)));
        let max_cx = area.x.saturating_add(area.width.saturating_sub(1));
        let cx = area
            .x
            .saturating_add(2)
            .saturating_add(u16::try_from(layout.cursor_col).unwrap_or(0))
            .min(max_cx);
        (cx, cy)
    }

    #[expect(clippy::too_many_arguments, reason = "internal render helper")]
    fn render_body_rows(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        ctx: ComposerRenderCtx<'_>,
        border_style: ratatui::style::Style,
        inner_w: u16,
        layout: &VisualLayout,
        visible_rows: usize,
        scroll_row: usize,
    ) {
        let prompt_glyph = if self.is_shell_mode() {
            Span::styled("! ", theme.shell_accent)
        } else if ctx.busy {
            Span::styled("↳ ", theme.accent)
        } else {
            Span::styled("❯ ", theme.user_bar)
        };

        for idx in 0..visible_rows {
            let row_y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(idx).unwrap_or(0));
            let visual_idx = scroll_row + idx;
            let pfx = if visual_idx == 0 {
                prompt_glyph.clone()
            } else {
                Span::raw("  ")
            };

            let mut spans = vec![Span::styled("│ ", border_style), pfx];
            let mut content_w = 0usize;

            if let Some(vrow) = layout.rows.get(visual_idx)
                && !self.text.is_empty()
            {
                let slice = &self.text[vrow.start..vrow.end];
                content_w = display_width(slice);
                spans.extend(style_composer_slice(
                    &self.text,
                    vrow.start,
                    vrow.end,
                    &self.pastes,
                    theme,
                ));

                if visual_idx + 1 == layout.rows.len()
                    && let Some(hint) = ctx.inline_hint
                {
                    let avail = usize::from(inner_w).saturating_sub(content_w);
                    if avail > 1 {
                        let clipped = crate::wrap::truncate_str_to_width(hint, avail);
                        content_w = content_w.saturating_add(display_width(&clipped));
                        spans.push(Span::styled(clipped, theme.dim));
                    }
                }
            } else if visual_idx == 0 && self.text.is_empty() {
                let placeholder = if ctx.busy {
                    "Steer this turn…"
                } else if !ctx.provider_ready {
                    "Press Enter to connect"
                } else {
                    "Message medal…"
                };
                let clipped = crate::wrap::truncate_str_to_width(placeholder, usize::from(inner_w));
                content_w = display_width(&clipped);
                spans.push(Span::styled(clipped, theme.dim));
            }

            let pad = usize::from(inner_w).saturating_sub(content_w);
            if pad > 0 {
                spans.push(Span::raw(" ".repeat(pad)));
            }
            spans.push(Span::styled(" │", border_style));
            Line::from(spans).render(Rect::new(area.x, row_y, area.width, 1), buf);
        }
    }

    fn render_reverse_search_row(
        &self,
        rs: &ReverseSearchState,
        row_rect: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        border_style: ratatui::style::Style,
        box_w: usize,
    ) -> (u16, u16) {
        let preview = rs
            .matches
            .get(rs.selected)
            .and_then(|&idx| self.history.get(idx))
            .map_or("(no match)", |s| s.lines().next().unwrap_or(""));
        let inner_search_w = box_w.saturating_sub(4);
        let msg = crate::wrap::truncate_str_to_width(
            &format!("(reverse-i-search)`{}`: {preview}", rs.query),
            inner_search_w,
        );
        let pad = inner_search_w.saturating_sub(display_width(&msg));
        Line::from(vec![
            Span::styled("│ ", border_style),
            Span::styled(msg, theme.info),
            Span::raw(" ".repeat(pad)),
            Span::styled(" │", border_style),
        ])
        .render(row_rect, buf);

        let query_prefix = format!("(reverse-i-search)`{}", rs.query);
        let query_w = display_width(&query_prefix).min(inner_search_w);
        let cx = row_rect
            .x
            .saturating_add(2)
            .saturating_add(u16::try_from(query_w).unwrap_or(0));
        (cx, row_rect.y)
    }

    fn exit_history_browse(&mut self) {
        if self.history_idx.take().is_some() {
            self.history_draft.clear();
            self.history_draft_pastes.clear();
        }
    }

    fn prune_orphaned_pastes(&mut self) {
        self.pastes
            .retain(|snippet| self.text.contains(&snippet.placeholder));
    }

    fn find_paste_span_strictly_containing(&self, pos: usize) -> Option<(usize, usize)> {
        for snippet in &self.pastes {
            let mut search_from = 0usize;
            while let Some(rel) = self.text[search_from..].find(&snippet.placeholder) {
                let start = search_from + rel;
                let end = start + snippet.placeholder.len();
                if pos > start && pos < end {
                    return Some((start, end));
                }
                search_from = end;
            }
        }
        None
    }

    fn snap_out_of_paste(&self, pos: usize) -> usize {
        if let Some((start, end)) = self.find_paste_span_strictly_containing(pos) {
            if pos.saturating_sub(start) <= end.saturating_sub(pos) {
                start
            } else {
                end
            }
        } else {
            pos
        }
    }

    fn expand_range_to_whole_pastes(
        &self,
        mut del_start: usize,
        mut del_end: usize,
    ) -> (usize, usize) {
        for snippet in &self.pastes {
            let mut search_from = 0usize;
            while let Some(rel) = self.text[search_from..].find(&snippet.placeholder) {
                let start = search_from + rel;
                let end = start + snippet.placeholder.len();
                if del_start < end && del_end > start {
                    del_start = del_start.min(start);
                    del_end = del_end.max(end);
                }
                search_from = end;
            }
        }
        (del_start, del_end)
    }

    fn find_paste_span_touching(&self, cursor: usize, backward: bool) -> Option<(usize, usize)> {
        for snippet in &self.pastes {
            let mut search_from = 0usize;
            while let Some(rel) = self.text[search_from..].find(&snippet.placeholder) {
                let start = search_from + rel;
                let end = start + snippet.placeholder.len();
                let hit = if backward {
                    cursor > start && cursor <= end
                } else {
                    cursor >= start && cursor < end
                };
                if hit {
                    return Some((start, end));
                }
                search_from = end;
            }
        }
        None
    }
}

fn expand_paste_placeholders(raw: &str, pastes: &[PasteSnippet]) -> String {
    if pastes.is_empty() {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut pos = 0usize;
    let mut used = vec![false; pastes.len()];
    while pos < raw.len() {
        let best = pastes
            .iter()
            .enumerate()
            .filter(|(idx, _)| !used[*idx])
            .filter_map(|(idx, p)| {
                raw[pos..]
                    .find(&p.placeholder)
                    .map(|rel| (pos + rel, idx, p))
            })
            .min_by_key(|(abs_start, idx, _)| (*abs_start, *idx));
        let Some((start, idx, snippet)) = best else {
            out.push_str(&raw[pos..]);
            break;
        };
        out.push_str(&raw[pos..start]);
        out.push_str(&snippet.content);
        used[idx] = true;
        pos = start + snippet.placeholder.len();
    }
    out
}

fn finalize_submission(expanded: &str) -> String {
    if expanded.trim().is_empty() {
        return String::new();
    }
    let mut start = 0usize;
    while let Some(rel_nl) = expanded[start..].find('\n') {
        if expanded[start..start + rel_nl].trim().is_empty() {
            start = start.saturating_add(rel_nl).saturating_add(1);
        } else {
            break;
        }
    }
    expanded[start..].trim_end().to_owned()
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal composer top border renderer"
)]
fn render_composer_top_border(
    area: Rect,
    buf: &mut Buffer,
    box_w: usize,
    shell_mode: bool,
    visual_line_count: usize,
    copy_notice: Option<&str>,
    border_style: ratatui::style::Style,
    theme: &ThemePalette,
) {
    let avail = box_w.saturating_sub(2);
    let (raw_right, right_style) = if let Some(msg) = copy_notice {
        (format!(" ✓ {msg} "), theme.success)
    } else if visual_line_count > 1 {
        (format!(" {visual_line_count} lines "), theme.dim)
    } else {
        (String::new(), theme.dim)
    };
    let (right_tag, show_right) = if raw_right.is_empty() {
        (String::new(), false)
    } else if copy_notice.is_some() && avail >= 6 {
        let budget = avail.saturating_sub(2);
        let clipped = crate::wrap::truncate_str_to_width(&raw_right, budget);
        let w = display_width(&clipped);
        (clipped, w > 0 && avail > w + 1)
    } else {
        let rw = display_width(&raw_right);
        let show = avail > rw + 4;
        (raw_right, show)
    };
    let right_w = display_width(&right_tag);
    let right_suffix_w = if show_right { right_w + 1 } else { 0 };

    let left_budget = avail.saturating_sub(right_suffix_w).saturating_sub(2);
    let left_tag = if shell_mode && left_budget >= 5 {
        crate::wrap::truncate_str_to_width(" Local shell ", left_budget)
    } else {
        String::new()
    };
    let left_used = if left_tag.is_empty() {
        0
    } else {
        1 + display_width(&left_tag)
    };
    let mid_dashes = avail
        .saturating_sub(left_used)
        .saturating_sub(right_suffix_w);

    let mut spans = vec![Span::styled("╭", border_style)];
    if !left_tag.is_empty() {
        spans.push(Span::styled("─", border_style));
        spans.push(Span::styled(left_tag, theme.dim));
    }
    if mid_dashes > 0 {
        spans.push(Span::styled("─".repeat(mid_dashes), border_style));
    }
    if show_right {
        spans.push(Span::styled(right_tag, right_style));
        spans.push(Span::styled("─", border_style));
    }
    spans.push(Span::styled("╮", border_style));
    Line::from(spans).render(Rect::new(area.x, area.y, area.width, 1), buf);
}

fn recompute_search_matches(history: &[String], rs: &mut ReverseSearchState) {
    let needle = rs.query.to_ascii_lowercase();
    rs.matches = history
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, item)| needle.is_empty() || item.to_ascii_lowercase().contains(&needle))
        .map(|(idx, _)| idx)
        .collect();
    rs.selected = 0;
}

fn expand_tabs(text: &str) -> String {
    if text.contains('\t') {
        text.replace('\t', "    ")
    } else {
        text.to_owned()
    }
}

fn style_composer_slice(
    full_text: &str,
    start: usize,
    end: usize,
    pastes: &[PasteSnippet],
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let slice = &full_text[start..end];
    if slice.is_empty() {
        return Vec::new();
    }

    if start == 0 {
        let trimmed_start = slice.len() - slice.trim_start().len();
        let rest = &slice[trimmed_start..];
        if let Some(after_slash) = rest.strip_prefix('/') {
            let tok_len = after_slash
                .find(char::is_whitespace)
                .map_or(rest.len(), |i| i + 1);
            let mut spans = Vec::new();
            if trimmed_start > 0 {
                spans.push(Span::raw(expand_tabs(&slice[..trimmed_start])));
            }
            spans.push(Span::styled(rest[..tok_len].to_owned(), theme.accent));
            spans.extend(highlight_inline_tokens(&rest[tok_len..], pastes, theme));
            return spans;
        }
        if let Some(after_bang) = rest.strip_prefix('!') {
            let mut spans = Vec::new();
            if trimmed_start > 0 {
                spans.push(Span::raw(expand_tabs(&slice[..trimmed_start])));
            }
            spans.push(Span::styled("!", theme.shell_accent));
            spans.push(Span::styled(expand_tabs(after_bang), theme.bold));
            return spans;
        }
    }

    highlight_inline_tokens(slice, pastes, theme)
}

fn highlight_inline_tokens(
    slice: &str,
    pastes: &[PasteSnippet],
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut idx = 0usize;
    let bytes = slice.as_bytes();
    let mut plain_start = 0usize;

    while idx < bytes.len() {
        // 1. 匹配折叠粘贴胶囊
        if let Some(snippet) = pastes
            .iter()
            .find(|p| slice[idx..].starts_with(&p.placeholder))
        {
            if idx > plain_start {
                spans.push(Span::styled(
                    expand_tabs(&slice[plain_start..idx]),
                    theme.normal,
                ));
            }
            spans.push(Span::styled(snippet.placeholder.clone(), theme.warn));
            idx += snippet.placeholder.len();
            plain_start = idx;
            continue;
        }

        // 2. 匹配 @path 引用标记
        let ch = slice[idx..].chars().next().unwrap_or(' ');
        if ch == '@' {
            let boundary = idx == 0
                || slice[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(|p| p.is_whitespace() || matches!(p, '(' | '[' | '"'));
            if boundary {
                let mut end = idx + 1;
                while end < bytes.len() {
                    let c = slice[end..].chars().next().unwrap_or(' ');
                    if c.is_whitespace() {
                        break;
                    }
                    end += c.len_utf8();
                }
                if end > idx + 1 {
                    if idx > plain_start {
                        spans.push(Span::styled(
                            expand_tabs(&slice[plain_start..idx]),
                            theme.normal,
                        ));
                    }
                    spans.push(Span::styled(slice[idx..end].to_owned(), theme.info));
                    idx = end;
                    plain_start = end;
                    continue;
                }
            }
        }

        idx += ch.len_utf8();
    }

    if plain_start < slice.len() {
        spans.push(Span::styled(
            expand_tabs(&slice[plain_start..]),
            theme.normal,
        ));
    }
    spans
}

#[derive(Debug, Clone)]
struct VisualRow {
    start: usize,
    end: usize,
}

#[derive(Debug, Clone)]
struct VisualLayout {
    rows: Vec<VisualRow>,
    cursor_row: usize,
    cursor_col: usize,
}

fn compute_visual_layout(text: &str, cursor: usize, inner_width: u16) -> VisualLayout {
    let max_cols = usize::from(inner_width.max(1));
    let mut rows = Vec::new();
    let mut row_start = 0usize;
    let mut row_width = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut cursor_found = false;

    for (idx, g) in text.grapheme_indices(true) {
        if idx == cursor && !cursor_found {
            cursor_row = rows.len();
            cursor_col = row_width;
            cursor_found = true;
        }

        if g == "\n" || g == "\r\n" {
            rows.push(VisualRow {
                start: row_start,
                end: idx,
            });
            row_start = idx.saturating_add(g.len());
            row_width = 0;
            continue;
        }

        let w = grapheme_display_width(g);
        if row_width > 0 && row_width.saturating_add(w) > max_cols {
            rows.push(VisualRow {
                start: row_start,
                end: idx,
            });
            row_start = idx;
            row_width = 0;
            if idx == cursor {
                cursor_row = rows.len();
                cursor_col = 0;
                cursor_found = true;
            }
        }
        row_width = row_width.saturating_add(w);
    }

    rows.push(VisualRow {
        start: row_start,
        end: text.len(),
    });
    if !cursor_found {
        cursor_row = rows.len().saturating_sub(1);
        cursor_col = row_width;
    }

    VisualLayout {
        rows,
        cursor_row,
        cursor_col,
    }
}

fn byte_offset_for_col(text: &str, row: &VisualRow, target_col: usize) -> usize {
    let mut col = 0usize;
    for (rel, g) in text[row.start..row.end].grapheme_indices(true) {
        let w = grapheme_display_width(g);
        if col.saturating_add(w) > target_col {
            return row.start + rel;
        }
        col = col.saturating_add(w);
    }
    row.end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_paste_collapse_expansion_and_pill_backspace() {
        let mut comp = ComposerState::new();
        let big = (1..=8)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        comp.handle_paste(&big);
        assert!(comp.text().contains("[Pasted #1 · 8 lines]"));

        comp.insert_char(' ');
        comp.insert_char('!');
        let submitted = comp.take_submission();
        assert!(submitted.contains("line 1\nline 2"));
        assert!(submitted.ends_with(" !"));
        assert!(comp.is_empty());

        comp.handle_paste(&big);
        comp.backspace();
        assert!(comp.is_empty());
    }

    #[test]
    fn protects_paste_capsule_atomically_and_preserves_leading_indentation() {
        let mut comp = ComposerState::new();
        comp.insert_char('a');
        comp.insert_char(' ');
        let big = "    def foo():\n        return 1\n    # 3\n    # 4\n    # 5\n    # 6";
        comp.handle_paste(big);
        comp.insert_char(' ');
        comp.insert_char('b');

        let pill_start = 2;
        let pill_end = comp.text().len() - 2;
        assert_eq!(comp.cursor(), comp.text().len());

        // Move left across 'b', ' ', then one Left jumps atomically from pill_end to pill_start
        comp.move_left();
        comp.move_left();
        assert_eq!(comp.cursor(), pill_end);
        comp.move_left();
        assert_eq!(comp.cursor(), pill_start);

        // One Right jumps atomically from pill_start to pill_end
        comp.move_right();
        assert_eq!(comp.cursor(), pill_end);

        // Move to pill_start and press Delete -> removes whole capsule cleanly
        comp.move_left();
        assert_eq!(comp.cursor(), pill_start);
        comp.delete();
        assert_eq!(comp.text(), "a  b");

        // Pasted indented code preserves leading spaces on take_submission()
        comp.clear();
        comp.handle_paste(big);
        let submitted = comp.take_submission();
        assert_eq!(submitted, big);
        assert!(submitted.starts_with("    def foo():"));

        // Leading blank lines are trimmed without stripping code indentation
        comp.set_text("\n  \n    let x = 1;\n        let y = 2;\n  \n");
        assert_eq!(comp.take_submission(), "    let x = 1;\n        let y = 2;");

        // Pure whitespace still submits empty
        comp.set_text("   \n\t  ");
        assert_eq!(comp.take_submission(), "");
    }

    #[test]
    fn supports_grapheme_clusters_and_ctrl_word_navigation() {
        let mut comp = ComposerState::new();
        // Family ZWJ emoji + combining accent + ASCII words
        comp.set_text("hi 👨‍👩‍👧‍👦 cafe\u{0301} end");

        // Ctrl+Left jumps word by word cleanly
        assert!(comp.handle_edit_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL), 40));
        assert_eq!(&comp.text()[comp.cursor()..], "end");
        assert!(comp.handle_edit_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL), 40));
        assert_eq!(&comp.text()[comp.cursor()..], "cafe\u{0301} end");
        assert!(comp.handle_edit_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL), 40));
        assert_eq!(&comp.text()[comp.cursor()..], "👨‍👩‍👧‍👦 cafe\u{0301} end");

        // Ctrl+Right jumps forward across ZWJ emoji atomically
        assert!(comp.handle_edit_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL), 40));
        assert_eq!(&comp.text()[comp.cursor()..], " cafe\u{0301} end");

        // Backspace deletes the entire ZWJ emoji cluster in a single keystroke
        comp.backspace();
        assert_eq!(comp.text(), "hi  cafe\u{0301} end");

        // Move right to after 'e\u{0301}' and backspace deletes combining cluster atomically
        comp.move_end();
        comp.move_word_left();
        comp.move_left(); // before space -> end of cafe\u{0301}
        comp.backspace();
        assert_eq!(comp.text(), "hi  caf end");
    }

    #[test]
    fn single_line_input_supports_mid_string_editing_and_graphemes() {
        let mut inp = SingleLineInput::with_text("alpha beta");
        assert!(inp.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL)));
        assert_eq!(inp.cursor(), 6);
        assert!(inp.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE)));
        assert_eq!(inp.text(), "alpha Xbeta");
        assert!(inp.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)));
        assert_eq!(inp.text(), "alpha Xeta");
        assert!(inp.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)));
        assert_eq!(inp.cursor(), 0);
        assert!(inp.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)));
        assert_eq!(inp.cursor(), inp.text().len());

        // Grapheme-safe backspace on ZWJ emoji
        inp.set_text("a👨‍👩‍👧‍👦b");
        assert!(inp.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)));
        assert!(inp.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)));
        assert_eq!(inp.text(), "ab");
    }

    #[test]
    fn moves_vertically_across_cjk_wrapped_lines_and_browses_history() {
        let mut comp = ComposerState::new();
        comp.push_history("first command");
        comp.push_history("second command");
        comp.set_text("draft");

        comp.history_prev();
        assert_eq!(comp.text(), "second command");
        comp.history_prev();
        assert_eq!(comp.text(), "first command");
        comp.history_next();
        comp.history_next();
        assert_eq!(comp.text(), "draft");

        comp.set_text("你好世界abcdef");
        assert!(comp.move_up(6));
        assert!(comp.cursor() < comp.text().len());
        assert!(comp.move_down(6));
    }

    #[test]
    fn renders_composer_with_ime_cursor_and_shell_styling() {
        let theme = ThemePalette::adaptive(true);
        let mut comp = ComposerState::new();
        comp.set_text("!git status");
        let area = Rect::new(0, 0, 50, 3);
        let mut buf = Buffer::empty(area);
        let cursor = comp.render(
            area,
            &mut buf,
            &theme,
            ComposerRenderCtx {
                busy: false,
                provider_ready: true,
                inline_hint: None,
                copy_notice: None,
            },
        );
        assert_eq!(cursor, Some((15, 1)));
        assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "╭");
        assert_eq!(buf.cell((49, 0)).unwrap().symbol(), "╮");
        assert_eq!(buf.cell((0, 1)).unwrap().symbol(), "│");
        assert_eq!(buf.cell((49, 1)).unwrap().symbol(), "│");
        assert_eq!(buf.cell((0, 2)).unwrap().symbol(), "╰");
        assert_eq!(buf.cell((49, 2)).unwrap().symbol(), "╯");
        assert_eq!(
            buf.cell((0, 0)).unwrap().style().fg,
            theme.composer_border.fg
        );
        assert!(
            buf.cell((0, 0))
                .unwrap()
                .style()
                .add_modifier
                .contains(ratatui::style::Modifier::DIM)
        );
        assert_eq!(
            buf.cell((49, 1)).unwrap().style().fg,
            theme.composer_border.fg
        );
        assert_eq!(
            buf.cell((0, 2)).unwrap().style().fg,
            theme.composer_border.fg
        );
    }

    #[test]
    fn renders_subtle_border_for_multiline_and_reverse_search() {
        for color in [true, false] {
            let theme = ThemePalette::adaptive(color);
            let mut comp = ComposerState::new();
            comp.set_text("line1\nline2");
            let h = comp.desired_height(30, 6);
            assert_eq!(h, 4);
            let area = Rect::new(0, 0, 30, h);
            let mut buf = Buffer::empty(area);
            let cursor = comp.render(
                area,
                &mut buf,
                &theme,
                ComposerRenderCtx {
                    busy: false,
                    provider_ready: true,
                    inline_hint: None,
                    copy_notice: None,
                },
            );
            assert!(cursor.is_some());
            assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "╭");
            assert_eq!(buf.cell((29, 0)).unwrap().symbol(), "╮");
            assert_eq!(buf.cell((0, h - 1)).unwrap().symbol(), "╰");
            assert_eq!(buf.cell((29, h - 1)).unwrap().symbol(), "╯");
            for y in 1..h - 1 {
                assert_eq!(buf.cell((0, y)).unwrap().symbol(), "│");
                assert_eq!(buf.cell((29, y)).unwrap().symbol(), "│");
            }
            let top_row: String = (0..30)
                .map(|x| buf.cell((x, 0)).unwrap().symbol())
                .collect();
            assert!(top_row.contains("2 lines"), "{top_row}");

            comp.set_history(vec!["git status".to_owned()]);
            comp.start_reverse_search();
            let sh = comp.desired_height(30, 6);
            let s_area = Rect::new(0, 0, 30, sh);
            let mut s_buf = Buffer::empty(s_area);
            let s_cursor = comp.render(
                s_area,
                &mut s_buf,
                &theme,
                ComposerRenderCtx {
                    busy: false,
                    provider_ready: true,
                    inline_hint: None,
                    copy_notice: None,
                },
            );
            assert!(s_cursor.is_some());
            assert_eq!(s_buf.cell((0, sh - 2)).unwrap().symbol(), "│");
            assert_eq!(s_buf.cell((29, sh - 2)).unwrap().symbol(), "│");
            assert_eq!(s_buf.cell((0, sh - 1)).unwrap().symbol(), "╰");
            assert_eq!(s_buf.cell((29, sh - 1)).unwrap().symbol(), "╯");
        }
    }

    #[test]
    fn preserves_right_border_with_tabs_and_pasted_backslashes() {
        let theme = ThemePalette::adaptive(false);
        let mut comp = ComposerState::new();
        comp.set_text("a\tbcdefghijklmnop");
        let h = comp.desired_height(20, 6);
        let area = Rect::new(0, 0, 20, h);
        let mut buf = Buffer::empty(area);
        let cursor = comp.render(
            area,
            &mut buf,
            &theme,
            ComposerRenderCtx {
                busy: false,
                provider_ready: true,
                inline_hint: None,
                copy_notice: None,
            },
        );
        assert!(cursor.is_some());
        assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "╭");
        assert_eq!(buf.cell((19, 0)).unwrap().symbol(), "╮");
        assert_eq!(buf.cell((0, h - 1)).unwrap().symbol(), "╰");
        assert_eq!(buf.cell((19, h - 1)).unwrap().symbol(), "╯");
        for y in 1..h.saturating_sub(1) {
            assert_eq!(
                buf.cell((19, y)).unwrap().symbol(),
                "│",
                "right border missing on row {y}"
            );
        }

        // 粘贴代码中的行尾反斜杠必须原样保留
        let script =
            "RUN apt-get update \\\n  && apt-get install -y curl\nline3\nline4\nline5\nline6";
        comp.clear();
        comp.handle_paste(script);
        assert_eq!(comp.take_submission(), script);

        // 第一个粘贴包含第二个胶囊占位文本时不应发生二次碰撞
        let fake_placeholder = "line1\nline2\nline3\nline4\nline5\n[Pasted #2 · 6 lines]\nline7";
        let real_second = "second_a\nsecond_b\nsecond_c\nsecond_d\nsecond_e\nsecond_f";
        comp.handle_paste(fake_placeholder);
        comp.insert_char('\n');
        comp.handle_paste(real_second);
        let combined = comp.take_submission();
        assert_eq!(combined, format!("{fake_placeholder}\n{real_second}"));
    }

    #[test]
    fn reverse_search_cancels_on_ctrl_c_and_preserves_draft() {
        let mut comp = ComposerState::new();
        comp.set_history(vec!["previous command".to_owned()]);
        comp.set_text("keep this draft");
        comp.start_reverse_search();
        assert!(comp.is_reverse_searching());

        assert!(
            comp.handle_reverse_search_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE,))
        );
        assert!(
            comp.handle_reverse_search_key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        );
        assert!(!comp.is_reverse_searching());
        assert_eq!(comp.text(), "keep this draft");
    }

    #[test]
    fn expanded_text_is_nondestructive_and_history_roundtrip_preserves_paste_capsules() {
        let mut comp = ComposerState::new();
        comp.set_history(vec!["earlier prompt".to_owned()]);
        let big = (1..=8)
            .map(|i| format!("payload line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        comp.insert_char('>');
        comp.insert_char(' ');
        comp.handle_paste(&big);

        let expanded = comp.expanded_text();
        assert_eq!(expanded, format!("> {big}"));
        assert!(comp.text().contains("[Pasted #1 · 8 lines]"));

        // Browse up to history and back down to draft -> paste capsule metadata survives
        comp.history_prev();
        assert_eq!(comp.text(), "earlier prompt");
        comp.history_next();
        assert!(comp.text().contains("[Pasted #1 · 8 lines]"));
        assert_eq!(comp.expanded_text(), format!("> {big}"));
        assert_eq!(comp.take_submission(), format!("> {big}"));
    }

    #[test]
    fn narrow_terminal_inner_width_is_consistent_across_height_and_render() {
        let theme = ThemePalette::adaptive(false);
        let mut comp = ComposerState::new();
        comp.set_text("abcdefghij");
        for width in 7..=13 {
            let h = comp.desired_height(width, 20);
            let area = Rect::new(0, 0, width, h);
            let mut buf = Buffer::empty(area);
            let cursor = comp.render(
                area,
                &mut buf,
                &theme,
                ComposerRenderCtx {
                    busy: false,
                    provider_ready: true,
                    inline_hint: None,
                    copy_notice: None,
                },
            );
            assert!(cursor.is_some());
            let expected_rows =
                10usize.div_ceil(usize::from(ComposerState::inner_width_for(width)));
            assert_eq!(usize::from(h), expected_rows + 2);
        }
    }

    #[test]
    fn borderless_compact_fallback_and_narrow_copy_notice_work() {
        let theme = ThemePalette::adaptive(true);
        let mut comp = ComposerState::new();
        comp.set_text("hello\nworld");
        assert_eq!(comp.desired_height(30, 1), 1);
        assert_eq!(comp.desired_height(30, 2), 2);
        comp.set_text("hello");
        assert_eq!(comp.desired_height(30, 2), 1);

        let area1 = Rect::new(0, 0, 16, 1);
        let mut buf1 = Buffer::empty(area1);
        let cur1 = comp.render(
            area1,
            &mut buf1,
            &theme,
            ComposerRenderCtx {
                busy: false,
                provider_ready: true,
                inline_hint: None,
                copy_notice: None,
            },
        );
        assert_eq!(cur1, Some((7, 0)));
        assert_eq!(buf1.cell((0, 0)).unwrap().symbol(), "❯");

        let area2 = Rect::new(0, 0, 14, 3);
        let mut buf2 = Buffer::empty(area2);
        let _ = comp.render(
            area2,
            &mut buf2,
            &theme,
            ComposerRenderCtx {
                busy: false,
                provider_ready: true,
                inline_hint: None,
                copy_notice: Some("Copied 123456 chars"),
            },
        );
        let top_row: String = (0..14)
            .map(|x| buf2.cell((x, 0)).unwrap().symbol())
            .collect();
        assert!(top_row.contains("✓"), "{top_row:?}");
    }
}
