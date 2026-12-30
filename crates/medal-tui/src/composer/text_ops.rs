//! 扩展字素簇边界、按词跳转原语及可复用单行文本输入控件（`SingleLineInput`）。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;

use crate::wrap::display_width;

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

pub(super) fn word_left_boundary(text: &str, cursor: usize) -> usize {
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

pub(super) fn word_right_boundary(text: &str, cursor: usize) -> usize {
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
