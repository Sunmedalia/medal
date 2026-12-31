use super::FullscreenState;

impl FullscreenState {
    /// 向上滚动指定行数，同时暂停自动贴底。
    pub fn scroll_up(&mut self, lines: usize) {
        if self.follow_tail {
            let max_s = self.last_total_lines.saturating_sub(self.last_pane_height);
            self.scroll = max_s.saturating_sub(lines);
        } else {
            self.scroll = self.scroll.saturating_sub(lines);
        }
        self.follow_tail = false;
    }

    /// 向下滚动指定行数；抵达末尾时自动恢复贴底跟随。
    pub fn scroll_down(&mut self, lines: usize) {
        let max_s = self.last_total_lines.saturating_sub(self.last_pane_height);
        self.scroll = self.scroll.saturating_add(lines).min(max_s);
        if self.scroll >= max_s {
            self.follow_tail = true;
        }
    }

    /// 向上翻一页。
    pub fn page_up(&mut self) {
        let step = self.last_pane_height.saturating_sub(2).max(1);
        self.scroll_up(step);
    }

    /// 向下翻一页。
    pub fn page_down(&mut self) {
        let step = self.last_pane_height.saturating_sub(2).max(1);
        self.scroll_down(step);
    }

    /// 跳转至对话顶部。
    pub fn jump_top(&mut self) {
        self.follow_tail = false;
        self.scroll = 0;
    }

    /// 跳转至对话末尾并恢复实时贴底。
    pub fn jump_bottom(&mut self) {
        self.scroll_hint_rect = ratatui::layout::Rect::ZERO;
        self.follow_tail = true;
        self.scroll = self.last_total_lines.saturating_sub(self.last_pane_height);
    }

    /// 精确滚动至指定视觉行偏移，自动钳制范围并同步贴底标志。
    pub fn scroll_to(&mut self, target: usize) {
        let max_s = self.last_total_lines.saturating_sub(self.last_pane_height);
        self.scroll = target.min(max_s);
        self.follow_tail = self.scroll >= max_s;
        if self.follow_tail {
            self.scroll_hint_rect = ratatui::layout::Rect::ZERO;
        }
    }
}

#[test]
fn paging_clamps_and_restores_follow_tail() {
    let mut state = FullscreenState {
        last_total_lines: 20,
        last_pane_height: 6,
        ..FullscreenState::default()
    };
    state.page_up();
    assert_eq!(state.scroll, 10);
    assert!(!state.follow_tail);
    state.scroll_up(usize::MAX);
    assert_eq!(state.scroll, 0);
    state.page_down();
    assert_eq!(state.scroll, 4);
    state.scroll_down(usize::MAX);
    assert_eq!(state.scroll, 14);
    assert!(state.follow_tail);
    state.last_total_lines = 2;
    state.jump_bottom();
    assert_eq!(state.scroll, 0);
}
