//! 真实 `crossterm` 标准输出表面与无头内存测试表面实现。

use std::io::Write;
use std::sync::atomic::Ordering;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::queue;
use crossterm::style::{Print, ResetColor};
use crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType, DisableLineWrap, EnableLineWrap,
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode, size as terminal_size,
};
use ratatui::buffer::{Buffer, Cell, CellDiffOption};
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::Style;
use ratatui::text::Line;

use crate::error::TuiError;

use super::{
    ALT_SCREEN_ACTIVE, KEYBOARD_ENHANCED, MOUSE_CAPTURE_ACTIVE, RAW_MODE_ACTIVE, TerminalSurface,
    apply_style_diff, format_osc52_sequence, negotiated_keyboard_enhancement_flags,
    write_styled_line, write_terminal_text,
};

/// 基于 `crossterm` 的真实标准输出终端表面。
#[derive(Debug)]
pub struct CrosstermSurface<W: Write> {
    pub(super) out: W,
    last_style: Style,
}

impl<W: Write> CrosstermSurface<W> {
    /// 包装底层写入端构造终端表面。
    pub fn new(out: W) -> Self {
        Self {
            out,
            last_style: Style::default(),
        }
    }
}

impl<W: Write> TerminalSurface for CrosstermSurface<W> {
    fn size(&self) -> Result<Size, TuiError> {
        let (w, h) = terminal_size()?;
        Ok(Size::new(w.max(1), h.max(1)))
    }

    fn cursor_position(&mut self) -> Result<Position, TuiError> {
        let (x, y) = crossterm::cursor::position()?;
        Ok(Position::new(x, y))
    }

    fn begin_sync(&mut self) -> Result<(), TuiError> {
        queue!(self.out, BeginSynchronizedUpdate, DisableLineWrap)?;
        Ok(())
    }

    fn end_sync(&mut self) -> Result<(), TuiError> {
        queue!(self.out, EnableLineWrap, EndSynchronizedUpdate)?;
        self.out.flush()?;
        Ok(())
    }

    fn clear_from(&mut self, x: u16, y: u16) -> Result<(), TuiError> {
        queue!(self.out, MoveTo(x, y), Clear(ClearType::FromCursorDown))?;
        Ok(())
    }

    fn emit_scrollback_lines(
        &mut self,
        start_y: u16,
        lines: &[Line<'static>],
    ) -> Result<(), TuiError> {
        queue!(
            self.out,
            MoveTo(0, start_y),
            Clear(ClearType::FromCursorDown)
        )?;
        for line in lines {
            write_styled_line(&mut self.out, line)?;
            queue!(self.out, ResetColor, Print("\r\n"))?;
        }
        self.last_style = Style::default();
        Ok(())
    }

    fn scroll_up_at_bottom(&mut self, bottom_y: u16, count: u16) -> Result<(), TuiError> {
        if count == 0 {
            return Ok(());
        }
        queue!(self.out, MoveTo(0, bottom_y))?;
        for _ in 0..count {
            queue!(self.out, Print("\r\n"))?;
        }
        Ok(())
    }

    fn draw_cells<'a, I>(&mut self, cells: I) -> Result<(), TuiError>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut prev_pos: Option<(u16, u16)> = None;
        for (x, y, cell) in cells {
            if matches!(cell.diff_option, CellDiffOption::Skip) {
                continue;
            }
            if prev_pos != Some((x.saturating_sub(1), y)) || prev_pos.is_none() {
                queue!(self.out, MoveTo(x, y))?;
            }
            prev_pos = Some((x, y));
            let cell_style = cell.style();
            if cell_style != self.last_style {
                apply_style_diff(&mut self.out, self.last_style, cell_style)?;
                self.last_style = cell_style;
            }
            if !write_terminal_text(&mut self.out, cell.symbol())? {
                queue!(self.out, Print(' '))?;
            }
        }
        if self.last_style != Style::default() {
            queue!(self.out, ResetColor)?;
            self.last_style = Style::default();
        }
        Ok(())
    }

    fn set_cursor(&mut self, pos: Option<Position>) -> Result<(), TuiError> {
        match pos {
            Some(p) => queue!(self.out, MoveTo(p.x, p.y), Show)?,
            None => queue!(self.out, Hide)?,
        }
        Ok(())
    }

    fn enter_alt_screen(&mut self) -> Result<(), TuiError> {
        queue!(self.out, EnterAlternateScreen, Hide)?;
        self.out.flush()?;
        ALT_SCREEN_ACTIVE.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn leave_alt_screen(&mut self) -> Result<(), TuiError> {
        let had_mouse = MOUSE_CAPTURE_ACTIVE.load(Ordering::SeqCst);
        if had_mouse {
            queue!(self.out, DisableMouseCapture)?;
        }
        queue!(self.out, LeaveAlternateScreen)?;
        self.out.flush()?;
        if had_mouse {
            MOUSE_CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
        }
        ALT_SCREEN_ACTIVE.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn set_mouse_capture(&mut self, enabled: bool) -> Result<(), TuiError> {
        if enabled == MOUSE_CAPTURE_ACTIVE.load(Ordering::SeqCst) {
            return Ok(());
        }
        if enabled {
            queue!(self.out, EnableMouseCapture)?;
        } else {
            queue!(self.out, DisableMouseCapture)?;
        }
        self.out.flush()?;
        MOUSE_CAPTURE_ACTIVE.store(enabled, Ordering::SeqCst);
        Ok(())
    }

    fn copy_to_clipboard(&mut self, text: &str) -> Result<(), TuiError> {
        if text.is_empty() {
            return Ok(());
        }
        let in_tmux = std::env::var("TMUX").is_ok_and(|v| !v.trim().is_empty());
        let in_screen = std::env::var("STY").is_ok_and(|v| !v.trim().is_empty());
        let seq = format_osc52_sequence(text, in_tmux, in_screen);
        self.out.write_all(seq.as_bytes())?;
        self.out.flush()?;
        Ok(())
    }

    fn suspend_raw(&mut self) -> Result<(), TuiError> {
        if MOUSE_CAPTURE_ACTIVE.swap(false, Ordering::SeqCst) {
            let _ = queue!(self.out, DisableMouseCapture);
        }
        if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
            let _ = queue!(self.out, PopKeyboardEnhancementFlags);
        }
        queue!(
            self.out,
            DisableBracketedPaste,
            EnableLineWrap,
            Show,
            EndSynchronizedUpdate
        )?;
        self.out.flush()?;
        if RAW_MODE_ACTIVE.swap(false, Ordering::SeqCst) {
            disable_raw_mode()?;
        }
        Ok(())
    }

    fn resume_raw(&mut self) -> Result<(), TuiError> {
        enable_raw_mode()?;
        RAW_MODE_ACTIVE.store(true, Ordering::SeqCst);
        queue!(self.out, EnableBracketedPaste)?;
        if let Some(flags) = negotiated_keyboard_enhancement_flags()
            && queue!(self.out, PushKeyboardEnhancementFlags(flags)).is_ok()
        {
            KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        }
        self.out.flush()?;
        Ok(())
    }
}

/// 基于内存 [`Buffer`] 的无头测试终端表面，捕获所有刷入 Scrollback 的历史文本。
#[derive(Debug)]
pub struct TestSurface {
    /// 底层内存帧缓冲。
    pub buffer: Buffer,
    /// 通过 `emit_scrollback_lines` 刷入原生 Scrollback 的所有行文本。
    pub scrollback: Vec<String>,
    /// 光标可见状态。
    pub cursor_visible: bool,
    /// 光标当前位置。
    pub cursor_pos: Position,
    /// 是否处于全屏 Alt-Screen。
    pub in_alt_screen: bool,
    /// 是否启用了终端鼠标捕获。
    pub mouse_capture: bool,
    /// 同步帧计数（用于断言原子性）。
    pub sync_frames: usize,
    /// `cursor_position` 查询次数（用于断言运行期不触发同步 stdin 光标查询）。
    pub cursor_position_calls: usize,
    /// 记录经由 `copy_to_clipboard` 写入剪贴板的文本历史。
    pub clipboard_writes: Vec<String>,
}

impl TestSurface {
    /// 构造指定尺寸的测试终端表面。
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            buffer: Buffer::empty(Rect::new(0, 0, width.max(1), height.max(1))),
            scrollback: Vec::new(),
            cursor_visible: false,
            cursor_pos: Position::new(0, 0),
            in_alt_screen: false,
            mouse_capture: false,
            sync_frames: 0,
            cursor_position_calls: 0,
            clipboard_writes: Vec::new(),
        }
    }

    /// 模拟终端窗口尺寸变化。
    pub fn resize(&mut self, width: u16, height: u16) {
        self.buffer = Buffer::empty(Rect::new(0, 0, width.max(1), height.max(1)));
    }

    /// 返回测试缓冲区当前指定行的纯文本内容。
    pub fn row_text(&self, y: u16) -> String {
        let mut s = String::new();
        if y >= self.buffer.area.height {
            return s;
        }
        for x in 0..self.buffer.area.width {
            if let Some(cell) = self.buffer.cell((x, y)) {
                s.push_str(cell.symbol());
            }
        }
        s.trim_end().to_owned()
    }
}

impl TerminalSurface for TestSurface {
    fn size(&self) -> Result<Size, TuiError> {
        let area = self.buffer.area;
        Ok(Size::new(area.width.max(1), area.height.max(1)))
    }

    fn cursor_position(&mut self) -> Result<Position, TuiError> {
        self.cursor_position_calls = self.cursor_position_calls.saturating_add(1);
        Ok(self.cursor_pos)
    }

    fn begin_sync(&mut self) -> Result<(), TuiError> {
        self.sync_frames = self.sync_frames.saturating_add(1);
        Ok(())
    }

    fn end_sync(&mut self) -> Result<(), TuiError> {
        Ok(())
    }

    fn clear_from(&mut self, _x: u16, y: u16) -> Result<(), TuiError> {
        for row in y..self.buffer.area.height {
            for col in 0..self.buffer.area.width {
                if let Some(cell) = self.buffer.cell_mut((col, row)) {
                    cell.reset();
                }
            }
        }
        Ok(())
    }

    fn emit_scrollback_lines(
        &mut self,
        start_y: u16,
        lines: &[Line<'static>],
    ) -> Result<(), TuiError> {
        self.clear_from(0, start_y)?;
        let height = self.buffer.area.height;
        let mut y = start_y;
        for line in lines {
            let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            self.scrollback.push(plain);
            if y.saturating_add(1) >= height {
                self.scroll_up_at_bottom(height.saturating_sub(1), 1)?;
            } else {
                y = y.saturating_add(1);
            }
        }
        self.cursor_pos = Position::new(0, y);
        Ok(())
    }

    fn scroll_up_at_bottom(&mut self, _bottom_y: u16, count: u16) -> Result<(), TuiError> {
        let shift = count.min(self.buffer.area.height);
        if shift == 0 {
            return Ok(());
        }
        let h = self.buffer.area.height;
        let w = self.buffer.area.width;
        for row in 0..h.saturating_sub(shift) {
            for col in 0..w {
                if let Some(src) = self.buffer.cell((col, row + shift)).cloned()
                    && let Some(dst) = self.buffer.cell_mut((col, row))
                {
                    *dst = src;
                }
            }
        }
        for row in h.saturating_sub(shift)..h {
            for col in 0..w {
                if let Some(dst) = self.buffer.cell_mut((col, row)) {
                    dst.reset();
                }
            }
        }
        Ok(())
    }

    fn draw_cells<'a, I>(&mut self, cells: I) -> Result<(), TuiError>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        for (x, y, cell) in cells {
            if x < self.buffer.area.width
                && y < self.buffer.area.height
                && let Some(dst) = self.buffer.cell_mut((x, y))
            {
                *dst = cell.clone();
            }
        }
        Ok(())
    }

    fn set_cursor(&mut self, pos: Option<Position>) -> Result<(), TuiError> {
        match pos {
            Some(p) => {
                self.cursor_visible = true;
                self.cursor_pos = p;
            }
            None => {
                self.cursor_visible = false;
            }
        }
        Ok(())
    }

    fn enter_alt_screen(&mut self) -> Result<(), TuiError> {
        self.in_alt_screen = true;
        Ok(())
    }

    fn leave_alt_screen(&mut self) -> Result<(), TuiError> {
        self.in_alt_screen = false;
        self.mouse_capture = false;
        Ok(())
    }

    fn set_mouse_capture(&mut self, enabled: bool) -> Result<(), TuiError> {
        self.mouse_capture = enabled;
        Ok(())
    }

    fn copy_to_clipboard(&mut self, text: &str) -> Result<(), TuiError> {
        if !text.is_empty() {
            self.clipboard_writes.push(text.to_owned());
        }
        Ok(())
    }

    fn suspend_raw(&mut self) -> Result<(), TuiError> {
        Ok(())
    }

    fn resume_raw(&mut self) -> Result<(), TuiError> {
        Ok(())
    }
}
