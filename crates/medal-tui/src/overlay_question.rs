//! `ask_user` 交互式提问浮窗状态机与渲染器：支持单选、多选、自定义自由文本输入与多题排队。

use std::collections::{BTreeSet, VecDeque};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use medal_protocol::{ToolCallId, TurnId, UserQuestionRequest, UserQuestionResponse};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::chrome::{render_box_bottom_hints, render_box_top};
use crate::composer::SingleLineInput;
use crate::popup::escape_untrusted_text;
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width, wrap_line};

/// 待用户回答的单条 `ask_user` 请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUserQuestion {
    /// 所属 Turn ID。
    pub turn_id: TurnId,
    /// 工具调用 ID。
    pub call_id: ToolCallId,
    /// 结构化问题与候选项载荷。
    pub request: UserQuestionRequest,
}

/// 模态 `ask_user` 交互面板状态（支持多个提问顺序排队）。
#[derive(Debug, Clone, Default)]
pub struct UserQuestionOverlayState {
    queue: VecDeque<PendingUserQuestion>,
    /// 当前高亮行下标（`0..options.len()` 为预设选项；`options.len()` 为自定义输入行）。
    pub selected: usize,
    /// 多选模式下已勾选的预设选项下标集合。
    pub checked: BTreeSet<usize>,
    /// 自定义自由文本草稿。
    pub freeform_input: String,
    freeform_cursor: usize,
    /// 当前是否处于自由文本编辑态。
    pub editing_freeform: bool,
}

impl UserQuestionOverlayState {
    /// 将新的提问请求入队；若此前为空则自动重置交互焦点。
    pub fn push(&mut self, req: PendingUserQuestion) {
        let was_empty = self.queue.is_empty();
        self.queue.push_back(req);
        if was_empty {
            self.reset_for_front();
        }
    }

    /// 队列中是否仍有待回答的提问。
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// 返回队首提问只读引用。
    pub fn front(&self) -> Option<&PendingUserQuestion> {
        self.queue.front()
    }

    fn reset_for_front(&mut self) {
        self.selected = 0;
        self.checked.clear();
        self.freeform_input.clear();
        self.freeform_cursor = 0;
        self.editing_freeform = self
            .queue
            .front()
            .is_some_and(|q| q.request.options.is_empty());
    }

    /// 处理鼠标滚轮上下切换问题选项。
    pub fn handle_mouse_scroll(&mut self, up: bool) -> bool {
        if self.editing_freeform {
            return false;
        }
        let Some(front) = self.queue.front() else {
            return false;
        };
        let total_rows = Self::row_count(&front.request).max(1);
        if up {
            self.selected = if self.selected == 0 {
                total_rows.saturating_sub(1)
            } else {
                self.selected.saturating_sub(1)
            };
        } else {
            self.selected = (self.selected + 1) % total_rows;
        }
        true
    }

    fn row_count(req: &UserQuestionRequest) -> usize {
        req.options.len() + usize::from(req.allow_freeform)
    }

    /// 处理单个按键事件；当用户完成提交或取消当前提问时返回 `Some((call_id, response))`。
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<(ToolCallId, UserQuestionResponse)> {
        let req = self.queue.front()?.request.clone();
        let has_options = !req.options.is_empty();
        let total_rows = Self::row_count(&req).max(1);
        let freeform_row = req.options.len();

        if self.editing_freeform {
            return self.handle_freeform_key(key, &req, has_options);
        }

        let no_mod = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => return self.pop_cancelled(),
            KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || no_mod => {
                self.selected = if self.selected == 0 {
                    total_rows.saturating_sub(1)
                } else {
                    self.selected.saturating_sub(1)
                };
            }
            KeyCode::Down | KeyCode::Char('j') if key.code == KeyCode::Down || no_mod => {
                self.selected = (self.selected + 1) % total_rows;
            }
            KeyCode::Char(c @ '1'..='9') if no_mod => {
                let idx = (c as usize).saturating_sub('1' as usize);
                if idx < total_rows {
                    self.selected = idx;
                    if req.multi_select && idx < req.options.len() {
                        toggle_index(&mut self.checked, idx);
                    } else if idx == freeform_row && req.allow_freeform {
                        self.editing_freeform = true;
                    }
                }
            }
            KeyCode::Char(' ') if no_mod => {
                if self.selected == freeform_row && req.allow_freeform {
                    self.editing_freeform = true;
                } else if req.multi_select && self.selected < req.options.len() {
                    toggle_index(&mut self.checked, self.selected);
                }
            }
            KeyCode::Enter => {
                if self.selected == freeform_row && req.allow_freeform {
                    if self.freeform_input.trim().is_empty() && self.checked.is_empty() {
                        self.editing_freeform = true;
                    } else {
                        return self.pop_submitted(&req);
                    }
                } else {
                    return self.pop_submitted(&req);
                }
            }
            KeyCode::Char(c) if no_mod && self.selected == freeform_row && req.allow_freeform => {
                self.editing_freeform = true;
                self.freeform_input.push(c);
                self.freeform_cursor = self.freeform_input.len();
            }
            _ => {}
        }
        None
    }

    fn handle_freeform_key(
        &mut self,
        key: KeyEvent,
        req: &UserQuestionRequest,
        has_options: bool,
    ) -> Option<(ToolCallId, UserQuestionResponse)> {
        match key.code {
            KeyCode::Esc => {
                if has_options {
                    self.editing_freeform = false;
                    None
                } else {
                    self.pop_cancelled()
                }
            }
            KeyCode::Enter => self.pop_submitted(req),
            _ => {
                let _ = SingleLineInput::edit_key(
                    &mut self.freeform_input,
                    &mut self.freeform_cursor,
                    key,
                );
                None
            }
        }
    }

    fn pop_cancelled(&mut self) -> Option<(ToolCallId, UserQuestionResponse)> {
        let front = self.queue.pop_front()?;
        self.reset_for_front();
        Some((
            front.call_id,
            UserQuestionResponse {
                selected_options: Vec::new(),
                freeform_text: None,
                cancelled: true,
            },
        ))
    }

    fn pop_submitted(
        &mut self,
        req: &UserQuestionRequest,
    ) -> Option<(ToolCallId, UserQuestionResponse)> {
        let mut selected_options = Vec::new();
        if req.multi_select {
            for &idx in &self.checked {
                if let Some(opt) = req.options.get(idx) {
                    selected_options.push(opt.label.clone());
                }
            }
            if selected_options.is_empty()
                && !self.editing_freeform
                && self.freeform_input.trim().is_empty()
                && let Some(opt) = req.options.get(self.selected)
            {
                selected_options.push(opt.label.clone());
            }
        } else if !self.editing_freeform
            && self.selected < req.options.len()
            && let Some(opt) = req.options.get(self.selected)
        {
            selected_options.push(opt.label.clone());
        }

        // 单选模式下选定了预设项时忽略先前放弃的自定义输入草稿，避免同时返回互相冲突的答案
        let freeform_text = if !req.multi_select && !selected_options.is_empty() {
            None
        } else {
            let trimmed = self.freeform_input.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };

        let front = self.queue.pop_front()?;
        self.reset_for_front();
        Some((
            front.call_id,
            UserQuestionResponse {
                selected_options,
                freeform_text,
                cancelled: false,
            },
        ))
    }

    /// 计算提问卡片所需渲染高度。
    pub fn desired_height(&self, width: u16, max_height: u16) -> u16 {
        let Some(front) = self.front() else {
            return 0;
        };
        let inner_w = width.saturating_sub(4).max(8);
        let safe_q = escape_untrusted_text(&front.request.question);
        let q_lines = wrap_line(&Line::raw(safe_q), inner_w, None, None)
            .len()
            .clamp(1, 3);
        let rows = Self::row_count(&front.request).clamp(1, 10);
        // 顶边框 + 问题行 + 空隔/提示 + 选项行 + 底边框
        let total = 2usize.saturating_add(q_lines).saturating_add(rows);
        u16::try_from(total)
            .unwrap_or(max_height)
            .clamp(5, max_height.max(5))
    }

    /// 渲染提问面板；当处于自由文本编辑态时返回硬件光标相对坐标。
    pub fn render(&self, area: Rect, buf: &mut Buffer, theme: &ThemePalette) -> Option<(u16, u16)> {
        let front = self.front()?;
        if area.width < 18 || area.height < 5 {
            return None;
        }
        let req = &front.request;
        let badge = if self.queue.len() > 1 {
            format!(" Question (1/{}) ", self.queue.len())
        } else {
            " Question ".to_owned()
        };
        let mode_tag = req.multi_select.then_some(("multi-select", theme.info));
        render_box_top(area, buf, &badge, mode_tag, theme.border_focus, theme.brand);

        let inner_w = usize::from(area.width).saturating_sub(4);
        let max_body = usize::from(area.height.saturating_sub(2));
        let mut cursor_pos = None;
        let mut row = 0usize;

        let q_wrapped = wrap_line(
            &Line::styled(escape_untrusted_text(&req.question), theme.bold),
            u16::try_from(inner_w).unwrap_or(u16::MAX),
            None,
            None,
        );
        for line in q_wrapped.into_iter().take(max_body.min(3)) {
            render_bordered_row(area, row, inner_w, &line, buf, theme);
            row += 1;
        }

        let total_rows = Self::row_count(req);
        let avail_opts = max_body.saturating_sub(row);
        let scroll = if avail_opts > 0 && self.selected >= avail_opts {
            self.selected + 1 - avail_opts
        } else {
            0
        };

        for idx in scroll..total_rows {
            if row >= max_body {
                break;
            }
            let is_sel = idx == self.selected;
            if idx < req.options.len() {
                let opt = &req.options[idx];
                let line = format_option_row(
                    idx,
                    &opt.label,
                    opt.description.as_deref(),
                    is_sel && !self.editing_freeform,
                    req.multi_select,
                    self.checked.contains(&idx),
                    inner_w,
                    theme,
                );
                render_bordered_row(area, row, inner_w, &line, buf, theme);
            } else {
                let (line, col_offset) = format_freeform_row(
                    &self.freeform_input,
                    is_sel,
                    self.editing_freeform,
                    inner_w,
                    theme,
                );
                render_bordered_row(area, row, inner_w, &line, buf, theme);
                if self.editing_freeform {
                    let cy = area
                        .y
                        .saturating_add(1)
                        .saturating_add(u16::try_from(row).unwrap_or(0));
                    let cx = area
                        .x
                        .saturating_add(2)
                        .saturating_add(u16::try_from(col_offset.min(inner_w)).unwrap_or(0));
                    cursor_pos = Some((cx, cy));
                }
            }
            row += 1;
        }

        while row < max_body {
            render_bordered_row(area, row, inner_w, &Line::default(), buf, theme);
            row += 1;
        }

        let hints: &[(&str, &str)] = if self.editing_freeform {
            if req.options.is_empty() {
                &[("Enter", "submit"), ("Esc", "skip")]
            } else {
                &[("Enter", "submit"), ("Esc", "back")]
            }
        } else if req.multi_select {
            &[
                ("↑/↓", "move"),
                ("Space", "toggle"),
                ("Enter", "confirm"),
                ("Esc", "skip"),
            ]
        } else {
            &[("↑/↓", "move"), ("Enter", "select"), ("Esc", "skip")]
        };
        render_box_bottom_hints(area, buf, hints, theme.border_focus, theme);

        cursor_pos
    }
}

fn toggle_index(set: &mut BTreeSet<usize>, idx: usize) {
    if !set.remove(&idx) {
        set.insert(idx);
    }
}

#[allow(clippy::too_many_arguments)]
fn format_option_row(
    idx: usize,
    label: &str,
    description: Option<&str>,
    is_sel: bool,
    multi_select: bool,
    checked: bool,
    inner_w: usize,
    theme: &ThemePalette,
) -> Line<'static> {
    let prefix = if multi_select {
        let box_str = if checked { "[x]" } else { "[ ]" };
        if is_sel {
            format!("▸ {box_str} {}. ", idx + 1)
        } else {
            format!("  {box_str} {}. ", idx + 1)
        }
    } else if is_sel {
        format!("▸ {}. ", idx + 1)
    } else {
        format!("  {}. ", idx + 1)
    };
    let row_st = if is_sel {
        theme.selection
    } else {
        theme.normal
    };
    let desc_st = if is_sel { theme.selection } else { theme.dim };
    let safe_label = escape_untrusted_text(label);
    let left = truncate_str_to_width(&format!("{prefix}{safe_label}"), inner_w);
    let mut spans = vec![Span::styled(left.clone(), row_st)];
    if let Some(desc) = description {
        let safe_desc = escape_untrusted_text(desc);
        let rem = inner_w.saturating_sub(display_width(&left) + 3);
        if rem >= 4 {
            spans.push(Span::styled(" — ", desc_st));
            spans.push(Span::styled(
                truncate_str_to_width(&safe_desc, rem),
                desc_st,
            ));
        }
    }
    Line::from(spans)
}

fn format_freeform_row(
    draft: &str,
    is_sel: bool,
    editing: bool,
    inner_w: usize,
    theme: &ThemePalette,
) -> (Line<'static>, usize) {
    let prefix = if editing {
        "✎ Answer: "
    } else if is_sel {
        "▸ Custom: "
    } else {
        "  Custom: "
    };
    let body = if draft.is_empty() && !editing {
        "(type a custom answer...)"
    } else {
        draft
    };
    let full = format!("{prefix}{body}");
    let clipped = truncate_str_to_width(&full, inner_w);
    let cursor_col = display_width(&truncate_str_to_width(&format!("{prefix}{draft}"), inner_w));
    let style = if editing {
        theme.accent
    } else if is_sel {
        theme.selection
    } else {
        theme.dim
    };
    (Line::from(Span::styled(clipped, style)), cursor_col)
}

fn render_bordered_row(
    area: Rect,
    row: usize,
    inner_w: usize,
    line: &Line<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let y = area
        .y
        .saturating_add(1)
        .saturating_add(u16::try_from(row).unwrap_or(0));
    let clipped = truncate_line_to_width(line, u16::try_from(inner_w).unwrap_or(u16::MAX));
    let used: usize = clipped
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let mut spans = vec![Span::styled("│ ", theme.border_focus)];
    spans.extend(clipped.spans);
    let pad = inner_w.saturating_sub(used);
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled(" │", theme.border_focus));
    Line::from(spans).render(Rect::new(area.x, y, area.width, 1), buf);
}

#[cfg(test)]
mod tests {
    use medal_protocol::UserQuestionOption;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn single_select_multi_select_freeform_and_cancel_work() {
        let mut st = UserQuestionOverlayState::default();
        st.push(PendingUserQuestion {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("q1").unwrap(),
            request: UserQuestionRequest {
                question: "Choose DB".to_owned(),
                options: vec![
                    UserQuestionOption {
                        label: "SQLite".to_owned(),
                        description: Some("Local".to_owned()),
                    },
                    UserQuestionOption {
                        label: "Postgres".to_owned(),
                        description: None,
                    },
                ],
                multi_select: false,
                allow_freeform: true,
            },
        });
        st.push(PendingUserQuestion {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("q2").unwrap(),
            request: UserQuestionRequest {
                question: "Features?".to_owned(),
                options: vec![
                    UserQuestionOption {
                        label: "Auth".to_owned(),
                        description: None,
                    },
                    UserQuestionOption {
                        label: "Metrics".to_owned(),
                        description: None,
                    },
                ],
                multi_select: true,
                allow_freeform: true,
            },
        });

        // Question 1: 下移选 Postgres 并回车提交
        assert!(st.handle_key(key(KeyCode::Down)).is_none());
        let (id1, resp1) = st.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(id1.as_str(), "q1");
        assert_eq!(resp1.selected_options, vec!["Postgres"]);
        assert!(!resp1.cancelled);

        // Question 2: 多选勾选两项并渲染验证不 panic
        let theme = ThemePalette::adaptive(true);
        let h = st.desired_height(60, 14);
        let mut buf = Buffer::empty(Rect::new(0, 0, 60, h));
        let _ = st.render(Rect::new(0, 0, 60, h), &mut buf, &theme);

        assert!(st.handle_key(key(KeyCode::Char(' '))).is_none());
        assert!(st.handle_key(key(KeyCode::Down)).is_none());
        assert!(st.handle_key(key(KeyCode::Char(' '))).is_none());
        let (id2, resp2) = st.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(id2.as_str(), "q2");
        assert_eq!(resp2.selected_options, vec!["Auth", "Metrics"]);
        assert!(st.is_empty());

        // 自由文本输入 + Esc 取消
        st.push(PendingUserQuestion {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("q3").unwrap(),
            request: UserQuestionRequest {
                question: "Name?".to_owned(),
                options: Vec::new(),
                multi_select: false,
                allow_freeform: true,
            },
        });
        assert!(st.editing_freeform);
        let (id3, resp3) = st.handle_key(key(KeyCode::Esc)).unwrap();
        assert_eq!(id3.as_str(), "q3");
        assert!(resp3.cancelled);
    }

    #[test]
    fn single_select_ignores_abandoned_freeform_and_escapes_untrusted_text() {
        let mut st = UserQuestionOverlayState::default();
        st.push(PendingUserQuestion {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("q_sec").unwrap(),
            request: UserQuestionRequest {
                question: "Pick \u{202e}engine".to_owned(),
                options: vec![UserQuestionOption {
                    label: "SQLite\u{202e}".to_owned(),
                    description: Some("fast\u{001b}[31m".to_owned()),
                }],
                multi_select: false,
                allow_freeform: true,
            },
        });

        let theme = ThemePalette::adaptive(true);
        let h = st.desired_height(60, 12);
        let mut buf = Buffer::empty(Rect::new(0, 0, 60, h));
        let _ = st.render(Rect::new(0, 0, 60, h), &mut buf, &theme);
        let rendered: String = buf
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(rendered.contains("\\u{202e}"), "{rendered}");
        assert!(!rendered.contains('\u{202e}'));

        // 先去 Custom 输入草稿后按 Esc 退回并选中预设项，不应附带废弃的 freeform_text
        assert!(st.handle_key(key(KeyCode::Down)).is_none());
        assert!(st.handle_key(key(KeyCode::Enter)).is_none());
        assert!(st.editing_freeform);
        assert!(st.handle_key(key(KeyCode::Char('x'))).is_none());
        assert!(st.handle_key(key(KeyCode::Esc)).is_none());
        assert!(!st.editing_freeform);
        assert!(st.handle_key(key(KeyCode::Up)).is_none());
        let (_, resp) = st.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(resp.selected_options, vec!["SQLite\u{202e}"]);
        assert_eq!(resp.freeform_text, None);
    }
}
