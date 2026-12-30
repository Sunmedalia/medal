//! 多行输入编辑器的文本编辑、光标移动、粘贴胶囊管理、历史导航与 `Ctrl+R` 增量反向搜索。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::render::byte_offset_for_col;
use super::text_ops::{
    next_grapheme_boundary, prev_grapheme_boundary, word_left_boundary, word_right_boundary,
};
use super::{ComposerState, PasteSnippet, ReverseSearchState};

const PASTE_COLLAPSE_MIN_LINES: usize = 6;
const PASTE_COLLAPSE_MIN_BYTES: usize = 400;
const MAX_HISTORY_ENTRIES: usize = 500;

impl ComposerState {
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
