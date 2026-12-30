//! Inline 原生滚动终端抽象、同步帧双缓冲刷新、`Alt-Screen` 切换与异常安全 `TerminalGuard`。

use std::io::{self, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::queue;
use crossterm::style::{
    Attribute, Attributes, Color as CtColor, Print, ResetColor, SetAttributes, SetBackgroundColor,
    SetForegroundColor,
};
use crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType, DisableLineWrap, EnableLineWrap,
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode, size as terminal_size, supports_keyboard_enhancement,
};
use ratatui::buffer::{Buffer, Cell, CellDiffOption};
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

use crate::error::TuiError;
use crate::wrap::wrap_line;

pub(crate) const MAX_OSC52_INPUT_BYTES: usize = 74_994;
const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

static RAW_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static ALT_SCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);
static MOUSE_CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_ONCE: Once = Once::new();

fn install_panic_restore_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal_best_effort();
            prev(info);
        }));
    });
}

fn restore_terminal_best_effort() {
    let mut stdout = io::stdout();
    let mut needs_flush = false;
    if MOUSE_CAPTURE_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = queue!(stdout, DisableMouseCapture);
        needs_flush = true;
    }
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = queue!(stdout, PopKeyboardEnhancementFlags);
        needs_flush = true;
    }
    if ALT_SCREEN_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = queue!(stdout, LeaveAlternateScreen);
        needs_flush = true;
    }
    if RAW_MODE_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = queue!(
            stdout,
            DisableBracketedPaste,
            EnableLineWrap,
            Show,
            EndSynchronizedUpdate
        );
        let _ = stdout.flush();
        let _ = disable_raw_mode();
    } else if needs_flush {
        let _ = stdout.flush();
    }
}

/// 根据终端键盘协议探测结果与宿主终端类型协商最安全的渐进式键盘增强标志。
///
/// - 在支持 Kitty 协议的原生终端（Kitty / `WezTerm` / Ghostty / iTerm2 / Warp）下启用
///   `DISAMBIGUATE_ESCAPE_CODES | REPORT_ALTERNATE_KEYS` 以精准识别 `Shift+Enter` 与组合键；
/// - 在 `tmux` 下仅请求保守的 `DISAMBIGUATE_ESCAPE_CODES`，避免 `REPORT_ALTERNATE_KEYS` 引发兼容性噪声；
/// - 不支持时返回 `None` 安全降级（仍支持 `Alt+Enter` / `Ctrl+J`）。
pub fn recommended_keyboard_enhancement_flags(
    supports_kitty: bool,
    term_program: Option<&str>,
    in_tmux: bool,
) -> Option<KeyboardEnhancementFlags> {
    if supports_kitty {
        return if in_tmux {
            Some(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        } else {
            Some(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS,
            )
        };
    }
    if !in_tmux
        && matches!(
            term_program,
            Some("WezTerm" | "ghostty" | "kitty" | "WarpTerminal" | "iTerm.app")
        )
    {
        return Some(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES);
    }
    None
}

fn negotiated_keyboard_enhancement_flags() -> Option<KeyboardEnhancementFlags> {
    let supports_kitty = supports_keyboard_enhancement().unwrap_or(false);
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    recommended_keyboard_enhancement_flags(supports_kitty, term_program.as_deref(), in_tmux)
}

/// RAII 终端保护器：启用 Raw Mode、Bracketed Paste 与可选 Kitty 键盘增强，并在退出或 Panic 时自动还原。
#[derive(Debug)]
pub struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    /// 初始化交互终端状态（启用 Raw Mode、Bracketed Paste 与渐进式键盘增强）。
    pub fn enter() -> Result<Self, TuiError> {
        install_panic_restore_hook();
        enable_raw_mode()?;
        RAW_MODE_ACTIVE.store(true, Ordering::SeqCst);
        let guard = Self { active: true };

        let mut stdout = io::stdout();
        queue!(stdout, EnableBracketedPaste)?;
        if let Some(flags) = negotiated_keyboard_enhancement_flags()
            && queue!(stdout, PushKeyboardEnhancementFlags(flags)).is_ok()
        {
            KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        }
        stdout.flush()?;

        Ok(guard)
    }

    /// 显式恢复终端状态。
    pub fn restore(&mut self) {
        if self.active {
            self.active = false;
            restore_terminal_best_effort();
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
        // 若正处于 panic 展开阶段，上游 BufWriter<Stdout> 可能在 panic hook 之后 drop 并刷出
        // 残留的 BeginSynchronizedUpdate / DisableLineWrap；此处再兜底闭合一次以保终端清洁。
        if std::thread::panicking() {
            let mut stdout = io::stdout();
            let _ = queue!(stdout, EnableLineWrap, Show, EndSynchronizedUpdate);
            let _ = stdout.flush();
        }
    }
}

/// 抽象终端表面原语，使 [`InlineTerminal`] 同时支持真实 `stdout` 与无 TTY 的 `TestBackend` 单元测试。
pub trait TerminalSurface {
    /// 查询当前终端尺寸 `(width, height)`。
    fn size(&self) -> Result<Size, TuiError>;
    /// 查询当前光标位置 `(x, y)`。
    fn cursor_position(&mut self) -> Result<Position, TuiError>;
    /// 开始同步帧更新批次（`CSI ? 2026 h`）。
    fn begin_sync(&mut self) -> Result<(), TuiError>;
    /// 结束同步帧更新批次（`CSI ? 2026 l`）并刷新输出。
    fn end_sync(&mut self) -> Result<(), TuiError>;
    /// 移动光标并清除从光标位置到屏幕底部的所有内容。
    fn clear_from(&mut self, x: u16, y: u16) -> Result<(), TuiError>;
    /// 在指定起行逐行输出待写入原生 Scrollback 的已折行样式文本（在全屏滚动区自然换行）。
    fn emit_scrollback_lines(
        &mut self,
        start_y: u16,
        lines: &[Line<'static>],
    ) -> Result<(), TuiError>;
    /// 在末行发出 `count` 个换行符，将顶部历史推入原生 Scrollback。
    fn scroll_up_at_bottom(&mut self, bottom_y: u16, count: u16) -> Result<(), TuiError>;
    /// 绘制差量单元格到指定屏幕坐标。
    fn draw_cells<'a, I>(&mut self, cells: I) -> Result<(), TuiError>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>;
    /// 设置或隐藏硬件光标。
    fn set_cursor(&mut self, pos: Option<Position>) -> Result<(), TuiError>;
    /// 切换到全屏 Alternate Screen（供 `/fullscreen` 使用）。
    fn enter_alt_screen(&mut self) -> Result<(), TuiError>;
    /// 离开全屏 Alternate Screen 并回到主屏 Inline 视口。
    fn leave_alt_screen(&mut self) -> Result<(), TuiError>;
    /// 启用或关闭终端鼠标滚轮事件捕获（`/fullscreen` 滚动用）。
    fn set_mouse_capture(&mut self, enabled: bool) -> Result<(), TuiError>;
    /// 将选中文本通过终端剪贴板原语（如 OSC 52）写入剪贴板。
    fn copy_to_clipboard(&mut self, text: &str) -> Result<(), TuiError>;
    /// 暂停 Raw Mode 与辅助键盘协议以便安全运行外部子进程（如 `!shell`）。
    fn suspend_raw(&mut self) -> Result<(), TuiError>;
    /// 从外部子进程恢复 Raw Mode 与辅助键盘协议。
    fn resume_raw(&mut self) -> Result<(), TuiError>;
}

/// 基于 `crossterm` 的真实标准输出终端表面。
#[derive(Debug)]
pub struct CrosstermSurface<W: Write> {
    out: W,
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

/// 具备动态高度、零闪烁同步输出与原生 Scrollback 写入能力的 Inline 视口终端管理器。
#[derive(Debug)]
pub struct InlineTerminal<S: TerminalSurface> {
    surface: S,
    viewport_area: Rect,
    screen_size: Size,
    last_cursor_offset_y: u16,
    previous_buf: Buffer,
    current_buf: Buffer,
    dirty_all: bool,
    alt_screen: bool,
    mouse_capture: bool,
    alt_previous_buf: Buffer,
    alt_current_buf: Buffer,
}

impl<S: TerminalSurface> InlineTerminal<S> {
    /// 构造 Inline 视口终端并查询初始光标起行。
    pub fn new(mut surface: S) -> Result<Self, TuiError> {
        let size = surface.size()?;
        let cursor = surface
            .cursor_position()
            .unwrap_or_else(|_| Position::new(0, 0));
        let start_y = if cursor.x > 0 {
            let next = cursor.y.saturating_add(1);
            if next >= size.height {
                surface.scroll_up_at_bottom(size.height.saturating_sub(1), 1)?;
                size.height.saturating_sub(1)
            } else {
                next
            }
        } else {
            cursor.y.min(size.height.saturating_sub(1))
        };

        Ok(Self {
            surface,
            viewport_area: Rect::new(0, start_y, size.width, 0),
            screen_size: size,
            last_cursor_offset_y: 0,
            previous_buf: Buffer::empty(Rect::ZERO),
            current_buf: Buffer::empty(Rect::ZERO),
            dirty_all: true,
            alt_screen: false,
            mouse_capture: false,
            alt_previous_buf: Buffer::empty(Rect::ZERO),
            alt_current_buf: Buffer::empty(Rect::ZERO),
        })
    }

    /// 返回底层终端表面引用（用于测试检查）。
    pub const fn surface(&self) -> &S {
        &self.surface
    }

    /// 返回最近一次观测到的终端几何尺寸。
    pub const fn screen_size(&self) -> Size {
        self.screen_size
    }

    /// 主动向终端查询并更新缓存的窗口尺寸；尺寸变化时在不读取 stdin 的前提下安全收敛视口锚点。
    pub fn refresh_size(&mut self) -> Result<Size, TuiError> {
        let size = self.surface.size()?;
        if size != self.screen_size {
            self.reanchor_on_resize(size);
        }
        Ok(size)
    }

    fn reanchor_on_resize(&mut self, new_size: Size) {
        self.screen_size = new_size;
        let max_y = new_size.height.saturating_sub(1);
        // 严禁在 EventStream 活跃或 BeginSynchronizedUpdate 期间调用 cursor_position() 读 stdin；
        // 直接按新终端高度将视口起行与缓存光标相对偏移收敛到合法边界内。
        let clamped_h = self.viewport_area.height.min(new_size.height);
        let max_top = if clamped_h > 0 {
            new_size.height.saturating_sub(clamped_h)
        } else {
            max_y
        };
        self.viewport_area.y = self.viewport_area.y.min(max_top).min(max_y);
        self.viewport_area.width = new_size.width;
        self.viewport_area.height = clamped_h;
        self.last_cursor_offset_y = self
            .last_cursor_offset_y
            .min(clamped_h.saturating_sub(1))
            .min(max_y);
        self.dirty_all = true;
    }

    /// 返回当前底部动态视口的屏幕几何区域。
    pub const fn viewport_area(&self) -> Rect {
        self.viewport_area
    }

    /// 返回当前是否处于全屏 Alt-Screen 模式。
    pub const fn is_alt_screen(&self) -> bool {
        self.alt_screen
    }

    /// 强迫下一帧全量重绘（例如执行 `Ctrl+L` 清屏之后）。
    pub fn invalidate(&mut self) {
        self.dirty_all = true;
    }

    /// 在单个同步更新批次中：将已完成行刷入原生 Scrollback，伸缩动态视口并绘制最新底部界面。
    pub fn sync_inline_frame<F>(
        &mut self,
        scrollback_lines: &[Line<'static>],
        desired_height: u16,
        render_fn: F,
    ) -> Result<(), TuiError>
    where
        F: FnOnce(Rect, &mut Buffer) -> Option<(u16, u16)>,
    {
        if self.alt_screen {
            return Ok(());
        }

        self.surface.begin_sync()?;
        let res = self.sync_inline_frame_inner(scrollback_lines, desired_height, render_fn);
        let end_res = self.surface.end_sync();
        res?;
        end_res
    }

    fn sync_inline_frame_inner<F>(
        &mut self,
        scrollback_lines: &[Line<'static>],
        desired_height: u16,
        render_fn: F,
    ) -> Result<(), TuiError>
    where
        F: FnOnce(Rect, &mut Buffer) -> Option<(u16, u16)>,
    {
        let new_size = self.surface.size()?;
        if new_size == self.screen_size {
            // 防御性收敛：即便尺寸已在 alt-screen 或 refresh_size 中提前更新，也确保起行不越界
            let clamped_y = self
                .viewport_area
                .y
                .min(self.screen_size.height.saturating_sub(1));
            if clamped_y != self.viewport_area.y
                || self.viewport_area.width != self.screen_size.width
            {
                self.viewport_area.y = clamped_y;
                self.viewport_area.width = self.screen_size.width;
                self.dirty_all = true;
            }
        } else {
            self.reanchor_on_resize(new_size);
            self.surface.clear_from(0, self.viewport_area.y)?;
        }

        if !scrollback_lines.is_empty() {
            let mut wrapped = Vec::new();
            for line in scrollback_lines {
                wrapped.extend(wrap_line(line, self.screen_size.width, None, None));
            }
            self.surface
                .emit_scrollback_lines(self.viewport_area.y, &wrapped)?;
            let pushed = u16::try_from(wrapped.len()).unwrap_or(u16::MAX);
            let max_y = self.screen_size.height.saturating_sub(1);
            self.viewport_area.y = self.viewport_area.y.saturating_add(pushed).min(max_y);
            self.dirty_all = true;
        }

        let target_h = desired_height.clamp(1, self.screen_size.height.max(1));
        self.ensure_viewport_height(target_h)?;

        let render_area = Rect::new(0, 0, self.screen_size.width, target_h);
        if self.current_buf.area == render_area {
            self.current_buf.reset();
        } else {
            self.current_buf = Buffer::empty(render_area);
        }
        let relative_cursor = render_fn(render_area, &mut self.current_buf);

        if self.dirty_all || self.previous_buf.area != render_area {
            self.surface.clear_from(0, self.viewport_area.y)?;
            self.previous_buf = Buffer::empty(render_area);
            self.dirty_all = false;
        }

        let offset_y = self.viewport_area.y;
        let diff_cells = self.previous_buf.diff(&self.current_buf);
        self.surface
            .draw_cells(diff_cells.into_iter().map(|(x, y, c)| (x, y + offset_y, c)))?;
        std::mem::swap(&mut self.previous_buf, &mut self.current_buf);

        if let Some((_, cy)) = relative_cursor {
            self.last_cursor_offset_y = cy.min(target_h.saturating_sub(1));
        } else {
            self.last_cursor_offset_y = self.last_cursor_offset_y.min(target_h.saturating_sub(1));
        }
        let abs_cursor = relative_cursor.map(|(cx, cy)| {
            Position::new(
                cx.min(self.screen_size.width.saturating_sub(1)),
                offset_y.saturating_add(cy.min(target_h.saturating_sub(1))),
            )
        });
        self.surface.set_cursor(abs_cursor)?;
        Ok(())
    }

    fn ensure_viewport_height(&mut self, target_h: u16) -> Result<(), TuiError> {
        let old_h = self.viewport_area.height;
        let bottom_limit = self.screen_size.height;
        let needed_bottom = self.viewport_area.y.saturating_add(target_h);

        if needed_bottom > bottom_limit {
            let overflow = needed_bottom.saturating_sub(bottom_limit);
            let bottom_y = bottom_limit.saturating_sub(1);
            let old_y = self.viewport_area.y;
            self.surface.scroll_up_at_bottom(bottom_y, overflow)?;
            self.viewport_area.y = old_y.saturating_sub(overflow);
            if !self.dirty_all
                && old_y >= overflow
                && old_h > 0
                && self.previous_buf.area.width == self.screen_size.width
            {
                // 视口顶部行已随终端上滚平移至新位置，仅需清理底部新增行并扩展 previous_buf，避免整屏重绘
                let keep_h = old_h.min(target_h).min(self.previous_buf.area.height);
                if target_h > keep_h {
                    self.surface
                        .clear_from(0, self.viewport_area.y.saturating_add(keep_h))?;
                }
                let resized_area = Rect::new(0, 0, self.screen_size.width, target_h);
                let mut resized = Buffer::empty(resized_area);
                for y in 0..keep_h {
                    for x in 0..self.screen_size.width {
                        if let Some(src) = self.previous_buf.cell((x, y))
                            && let Some(dst) = resized.cell_mut((x, y))
                        {
                            *dst = src.clone();
                        }
                    }
                }
                self.previous_buf = resized;
            } else {
                self.dirty_all = true;
            }
        } else if target_h < old_h {
            self.surface
                .clear_from(0, self.viewport_area.y.saturating_add(target_h))?;
            if !self.dirty_all && self.previous_buf.area.height > target_h {
                // 裁剪 previous_buf 到较矮的新高度，保留重叠区域差量避免闪烁
                let clipped_area = Rect::new(0, 0, self.screen_size.width, target_h);
                let mut clipped = Buffer::empty(clipped_area);
                for y in 0..target_h {
                    for x in 0..self.screen_size.width {
                        if let Some(src) = self.previous_buf.cell((x, y))
                            && let Some(dst) = clipped.cell_mut((x, y))
                        {
                            *dst = src.clone();
                        }
                    }
                }
                self.previous_buf = clipped;
            }
        } else if target_h > old_h && !self.dirty_all {
            // 扩张高度且无需滚动：扩展 previous_buf 并清理新增空行区域
            self.surface
                .clear_from(0, self.viewport_area.y.saturating_add(old_h))?;
            let expanded_area = Rect::new(0, 0, self.screen_size.width, target_h);
            let mut expanded = Buffer::empty(expanded_area);
            for y in 0..old_h.min(self.previous_buf.area.height) {
                for x in 0..self.screen_size.width.min(self.previous_buf.area.width) {
                    if let Some(src) = self.previous_buf.cell((x, y))
                        && let Some(dst) = expanded.cell_mut((x, y))
                    {
                        *dst = src.clone();
                    }
                }
            }
            self.previous_buf = expanded;
        }

        self.viewport_area.height = target_h;
        self.viewport_area.width = self.screen_size.width;
        Ok(())
    }

    /// 进入全屏 Alternate Screen 模式（用于 `/fullscreen` 交互式全屏工作区）。
    pub fn enter_alt_screen(&mut self) -> Result<(), TuiError> {
        if !self.alt_screen {
            self.surface.enter_alt_screen()?;
            self.alt_screen = true;
            self.alt_previous_buf = Buffer::empty(Rect::ZERO);
        }
        Ok(())
    }

    /// 离开全屏 Alternate Screen 并恢复 Inline 视口整洁重绘。
    pub fn leave_alt_screen(&mut self) -> Result<(), TuiError> {
        if self.alt_screen {
            self.surface.set_mouse_capture(false)?;
            self.mouse_capture = false;
            self.surface.leave_alt_screen()?;
            self.alt_screen = false;
            self.dirty_all = true;
        }
        Ok(())
    }

    /// 控制全屏模式下的鼠标滚轮事件捕获状态。
    pub fn set_mouse_capture(&mut self, enabled: bool) -> Result<(), TuiError> {
        if self.mouse_capture != enabled {
            self.surface.set_mouse_capture(enabled)?;
            self.mouse_capture = enabled;
        }
        Ok(())
    }

    /// 将文本通过底层终端表面（如 OSC 52）写入剪贴板。
    pub fn copy_to_clipboard(&mut self, text: &str) -> Result<(), TuiError> {
        self.surface.copy_to_clipboard(text)
    }

    /// 在全屏 Alternate Screen 模式下同步绘制整屏界面。
    pub fn draw_fullscreen<F>(&mut self, render_fn: F) -> Result<(), TuiError>
    where
        F: FnOnce(Rect, &mut Buffer) -> Option<(u16, u16)>,
    {
        if !self.alt_screen {
            return Ok(());
        }
        self.surface.begin_sync()?;
        let res = (|| -> Result<(), TuiError> {
            let size = self.surface.size()?;
            self.screen_size = size;
            let area = Rect::new(0, 0, size.width, size.height);
            if self.alt_current_buf.area == area {
                self.alt_current_buf.reset();
            } else {
                self.alt_current_buf = Buffer::empty(area);
            }
            let cursor = render_fn(area, &mut self.alt_current_buf);

            if self.alt_previous_buf.area != area {
                self.surface.clear_from(0, 0)?;
                self.alt_previous_buf = Buffer::empty(area);
            }
            let diff = self.alt_previous_buf.diff(&self.alt_current_buf);
            self.surface.draw_cells(diff.into_iter())?;
            std::mem::swap(&mut self.alt_previous_buf, &mut self.alt_current_buf);
            let pos = cursor.map(|(x, y)| {
                Position::new(
                    x.min(size.width.saturating_sub(1)),
                    y.min(size.height.saturating_sub(1)),
                )
            });
            self.surface.set_cursor(pos)?;
            Ok(())
        })();
        let end = self.surface.end_sync();
        res?;
        end
    }

    /// 清除当前底部 Inline 视口并执行 `Ctrl+L` 清屏重锚。
    pub fn reset_screen_for_redraw(&mut self) -> Result<(), TuiError> {
        if self.alt_screen {
            self.alt_previous_buf = Buffer::empty(Rect::ZERO);
        } else {
            self.surface.clear_from(0, 0)?;
            self.viewport_area.y = 0;
            self.viewport_area.height = 0;
            self.dirty_all = true;
        }
        Ok(())
    }

    /// 优雅退出 Inline 视口时将光标移至视口末尾下方，避免后续终端提示符覆盖内容。
    pub fn finish_inline(&mut self) -> Result<(), TuiError> {
        if self.alt_screen {
            self.leave_alt_screen()?;
        }
        if let Ok(size) = self.surface.size() {
            self.screen_size = size;
        }
        self.surface.begin_sync()?;
        let end_y = self
            .viewport_area
            .y
            .saturating_add(self.viewport_area.height)
            .min(self.screen_size.height.saturating_sub(1));
        self.surface.set_cursor(Some(Position::new(0, end_y)))?;
        self.surface.scroll_up_at_bottom(end_y, 1)?;
        self.surface.end_sync()?;
        Ok(())
    }

    /// 暂时挂起 TUI（恢复正常终端模式与光标）以运行本地 `!shell` 命令，结束后自动重锚恢复。
    pub async fn suspend_for_external<F, Fut, T>(&mut self, f: F) -> Result<T, TuiError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let was_alt = self.alt_screen;
        let was_mouse = self.mouse_capture;
        if was_alt {
            self.leave_alt_screen()?;
        }
        self.surface.clear_from(0, self.viewport_area.y)?;
        self.surface
            .set_cursor(Some(Position::new(0, self.viewport_area.y)))?;
        self.surface.suspend_raw()?;

        let out = f().await;

        self.surface.resume_raw()?;
        let size = self.surface.size()?;
        let cursor = self
            .surface
            .cursor_position()
            .unwrap_or_else(|_| Position::new(0, self.viewport_area.y));
        let start_y = if cursor.x > 0 {
            let next = cursor.y.saturating_add(1);
            if next >= size.height {
                self.surface
                    .scroll_up_at_bottom(size.height.saturating_sub(1), 1)?;
                size.height.saturating_sub(1)
            } else {
                next
            }
        } else {
            cursor.y.min(size.height.saturating_sub(1))
        };
        self.screen_size = size;
        self.viewport_area = Rect::new(0, start_y, size.width, 0);
        self.dirty_all = true;
        if was_alt {
            self.enter_alt_screen()?;
            self.set_mouse_capture(was_mouse)?;
        }
        Ok(out)
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i + 3 <= bytes.len() {
        let b0 = bytes[i];
        let b1 = bytes[i + 1];
        let b2 = bytes[i + 2];
        out.push(char::from(BASE64_TABLE[usize::from(b0 >> 2)]));
        out.push(char::from(
            BASE64_TABLE[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        out.push(char::from(
            BASE64_TABLE[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))],
        ));
        out.push(char::from(BASE64_TABLE[usize::from(b2 & 0x3f)]));
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let b0 = bytes[i];
        out.push(char::from(BASE64_TABLE[usize::from(b0 >> 2)]));
        out.push(char::from(BASE64_TABLE[usize::from((b0 & 0x03) << 4)]));
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let b0 = bytes[i];
        let b1 = bytes[i + 1];
        out.push(char::from(BASE64_TABLE[usize::from(b0 >> 2)]));
        out.push(char::from(
            BASE64_TABLE[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        out.push(char::from(BASE64_TABLE[usize::from((b1 & 0x0f) << 2)]));
        out.push('=');
    }
    out
}

fn is_untrusted_terminal_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

// 换行和制表符已经由布局层处理。仅允许渲染器自身生成终端控制序列，并硬剥离 BiDi 欺骗符。
fn write_terminal_text(out: &mut impl Write, text: &str) -> io::Result<bool> {
    let mut wrote = false;
    for part in text
        .split(is_untrusted_terminal_control)
        .filter(|part| !part.is_empty())
    {
        queue!(out, Print(part))?;
        wrote = true;
    }
    Ok(wrote)
}

fn write_styled_line<W: Write>(out: &mut W, line: &Line<'static>) -> io::Result<()> {
    let mut active = Style::default();
    for span in &line.spans {
        let target = line.style.patch(span.style);
        if target != active {
            apply_style_diff(out, active, target)?;
            active = target;
        }
        let _ = write_terminal_text(out, span.content.as_ref())?;
    }
    Ok(())
}

fn apply_style_diff<W: Write>(out: &mut W, from: Style, to: Style) -> io::Result<()> {
    if to == Style::default() {
        return queue!(out, ResetColor);
    }
    let from_mods = from.add_modifier;
    let to_mods = to.add_modifier;
    if !from_mods.difference(to_mods).is_empty()
        || (from.fg.is_some() && to.fg.is_none())
        || (from.bg.is_some() && to.bg.is_none())
    {
        queue!(out, ResetColor)?;
        if let Some(fg) = to.fg {
            queue!(out, SetForegroundColor(map_color(fg)))?;
        }
        if let Some(bg) = to.bg {
            queue!(out, SetBackgroundColor(map_color(bg)))?;
        }
        let attrs = map_modifiers(to_mods);
        if !attrs.is_empty() {
            queue!(out, SetAttributes(attrs))?;
        }
        return Ok(());
    }

    if from.fg != to.fg
        && let Some(fg) = to.fg
    {
        queue!(out, SetForegroundColor(map_color(fg)))?;
    }
    if from.bg != to.bg
        && let Some(bg) = to.bg
    {
        queue!(out, SetBackgroundColor(map_color(bg)))?;
    }
    let added = to_mods.difference(from_mods);
    if !added.is_empty() {
        queue!(out, SetAttributes(map_modifiers(added)))?;
    }
    Ok(())
}

const fn map_color(color: Color) -> CtColor {
    match color {
        Color::Reset => CtColor::Reset,
        Color::Black => CtColor::Black,
        Color::Red => CtColor::DarkRed,
        Color::Green => CtColor::DarkGreen,
        Color::Yellow => CtColor::DarkYellow,
        Color::Blue => CtColor::DarkBlue,
        Color::Magenta => CtColor::DarkMagenta,
        Color::Cyan => CtColor::DarkCyan,
        Color::Gray => CtColor::Grey,
        Color::DarkGray => CtColor::DarkGrey,
        Color::LightRed => CtColor::Red,
        Color::LightGreen => CtColor::Green,
        Color::LightYellow => CtColor::Yellow,
        Color::LightBlue => CtColor::Blue,
        Color::LightMagenta => CtColor::Magenta,
        Color::LightCyan => CtColor::Cyan,
        Color::White => CtColor::White,
        Color::Rgb(r, g, b) => CtColor::Rgb { r, g, b },
        Color::Indexed(idx) => CtColor::AnsiValue(idx),
    }
}

fn map_modifiers(m: Modifier) -> Attributes {
    let mut attrs = Attributes::default();
    if m.contains(Modifier::BOLD) {
        attrs.set(Attribute::Bold);
    }
    if m.contains(Modifier::DIM) {
        attrs.set(Attribute::Dim);
    }
    if m.contains(Modifier::ITALIC) {
        attrs.set(Attribute::Italic);
    }
    if m.contains(Modifier::UNDERLINED) {
        attrs.set(Attribute::Underlined);
    }
    if m.contains(Modifier::REVERSED) {
        attrs.set(Attribute::Reverse);
    }
    if m.contains(Modifier::CROSSED_OUT) {
        attrs.set(Attribute::CrossedOut);
    }
    attrs
}

pub(crate) fn format_osc52_sequence(text: &str, in_tmux: bool, in_screen: bool) -> String {
    let payload = truncate_utf8_bytes(text, MAX_OSC52_INPUT_BYTES);
    let b64 = encode_base64(payload.as_bytes());
    if in_tmux {
        format!("\x1bPtmux;\x1b\x1b]52;c;{b64}\x07\x1b\\")
    } else if in_screen {
        // GNU screen 限制单段 DCS 字符串长度，按 <= 760 字节分片包装透传
        let raw_osc = format!("\x1b]52;c;{b64}\x07");
        let bytes = raw_osc.as_bytes();
        let mut out = String::with_capacity(bytes.len() + (bytes.len() / 760 + 1) * 4);
        for chunk in bytes.chunks(760) {
            let s = std::str::from_utf8(chunk).unwrap_or("");
            out.push_str("\x1bP");
            out.push_str(s);
            out.push_str("\x1b\\");
        }
        out
    } else {
        format!("\x1b]52;c;{b64}\x07")
    }
}

#[cfg(test)]
mod tests {
    use ratatui::text::Span;
    use ratatui::widgets::{Paragraph, Widget};

    use super::*;

    #[test]
    fn scrollback_and_cells_filter_untrusted_controls() {
        let raw = "汉字\x1b[2J\r\x07\u{009b}\u{202e}ok";
        let mut output = Vec::new();
        write_styled_line(&mut output, &Line::raw(raw)).unwrap();
        assert_eq!(output, "汉字[2Jok".as_bytes());
        let mut surface = CrosstermSurface::new(Vec::new());
        let mut cell = Cell::default();
        cell.set_symbol(raw);
        surface.draw_cells(std::iter::once((0, 0, &cell))).unwrap();
        let mut expected = CrosstermSurface::new(Vec::new());
        cell.set_symbol("汉字[2Jok");
        expected.draw_cells(std::iter::once((0, 0, &cell))).unwrap();
        assert_eq!(surface.out, expected.out);

        // 纯控制字符单元格必须补写空格，防止后续连续单元格光标左偏错位
        let mut ctrl_surface = CrosstermSurface::new(Vec::new());
        let mut ctrl_cell = Cell::default();
        ctrl_cell.set_symbol("\x1b\x07\r");
        let mut next_cell = Cell::default();
        next_cell.set_symbol("X");
        ctrl_surface
            .draw_cells([(0, 0, &ctrl_cell), (1, 0, &next_cell)].into_iter())
            .unwrap();

        let mut space_surface = CrosstermSurface::new(Vec::new());
        let mut space_cell = Cell::default();
        space_cell.set_symbol(" ");
        space_surface
            .draw_cells([(0, 0, &space_cell), (1, 0, &next_cell)].into_iter())
            .unwrap();
        assert_eq!(ctrl_surface.out, space_surface.out);
    }

    #[test]
    fn inline_terminal_grows_shrinks_and_pushes_scrollback_cleanly() {
        let surface = TestSurface::new(40, 10);
        let mut term = InlineTerminal::new(surface).unwrap();

        // 1. 初始高度为 3 的视口，位于 y = 0
        term.sync_inline_frame(&[], 3, |area, buf| {
            Paragraph::new("line A\nline B\nstatus").render(area, buf);
            Some((2, 0))
        })
        .unwrap();
        assert_eq!(term.viewport_area(), Rect::new(0, 0, 40, 3));
        assert_eq!(term.surface().row_text(0), "line A");
        assert_eq!(term.surface().row_text(2), "status");
        assert_eq!(term.surface().cursor_pos, Position::new(2, 0));

        // 2. 注入 2 行历史到原生 scrollback，视口向下推移至 y = 2
        term.sync_inline_frame(
            &[Line::from("history 1"), Line::from("history 2")],
            3,
            |area, buf| {
                Paragraph::new("prompt\nmid\nfooter").render(area, buf);
                Some((1, 0))
            },
        )
        .unwrap();
        assert_eq!(
            term.surface().scrollback,
            vec!["history 1".to_owned(), "history 2".to_owned()]
        );
        assert_eq!(term.viewport_area(), Rect::new(0, 2, 40, 3));
        assert_eq!(term.surface().row_text(2), "prompt");

        // 3. 视口扩展到 9 行（2 + 9 = 11 > 10），应向上滚动 1 行并完整绘制
        term.sync_inline_frame(&[], 9, |area, buf| {
            let mut rows = Vec::new();
            for idx in 0..9 {
                rows.push(Line::from(Span::raw(format!("row {idx}"))));
            }
            Paragraph::new(rows).render(area, buf);
            None
        })
        .unwrap();
        assert_eq!(term.viewport_area(), Rect::new(0, 1, 40, 9));
        assert_eq!(term.surface().row_text(1), "row 0");
        assert_eq!(term.surface().row_text(9), "row 8");

        // 4. 收缩到 2 行时，原残留行应被彻底清空
        term.sync_inline_frame(&[], 2, |area, buf| {
            Paragraph::new("short 0\nshort 1").render(area, buf);
            None
        })
        .unwrap();
        assert_eq!(term.viewport_area(), Rect::new(0, 1, 40, 2));
        assert_eq!(term.surface().row_text(1), "short 0");
        assert_eq!(term.surface().row_text(2), "short 1");
        for cleared in 3..10 {
            assert_eq!(term.surface().row_text(cleared), "");
        }
    }

    #[tokio::test]
    async fn mouse_capture_resets_on_leave_and_restores_across_suspend() {
        let mut term = InlineTerminal::new(TestSurface::new(40, 10)).unwrap();
        assert!(!term.surface().in_alt_screen);
        assert!(!term.surface().mouse_capture);

        term.enter_alt_screen().unwrap();
        term.set_mouse_capture(true).unwrap();
        assert!(term.surface().in_alt_screen);
        assert!(term.surface().mouse_capture);

        let ran = term
            .suspend_for_external(|| async { "shell_done" })
            .await
            .unwrap();
        assert_eq!(ran, "shell_done");
        assert!(term.surface().in_alt_screen);
        assert!(term.surface().mouse_capture);

        term.leave_alt_screen().unwrap();
        assert!(!term.surface().in_alt_screen);
        assert!(!term.surface().mouse_capture);
    }

    #[test]
    fn refresh_size_and_sync_inline_frame_clamp_viewport_without_querying_stdin_cursor() {
        let mut surface = TestSurface::new(80, 24);
        surface.cursor_pos = Position::new(0, 20);
        let mut term = InlineTerminal::new(surface).unwrap();
        assert_eq!(term.viewport_area().y, 20);
        assert_eq!(term.surface().cursor_position_calls, 1);

        term.surface.resize(80, 10);
        let new_sz = term.refresh_size().unwrap();
        assert_eq!(new_sz, Size::new(80, 10));
        assert!(term.viewport_area().y < 10);
        assert_eq!(
            term.surface().cursor_position_calls,
            1,
            "refresh_size must not call cursor_position() while EventStream is active"
        );

        term.sync_inline_frame(&[], 4, |area, buf| {
            Paragraph::new("ok").render(area, buf);
            Some((2, 2))
        })
        .unwrap();
        assert!(term.viewport_area().y + term.viewport_area().height <= 10);
        assert_eq!(term.last_cursor_offset_y, 2);
        assert_eq!(term.surface().cursor_position_calls, 1);

        // 光标在流式输出期间隐藏时仍保持 last_cursor_offset_y 合理且不读 stdin
        term.sync_inline_frame(&[], 4, |area, buf| {
            Paragraph::new("streaming").render(area, buf);
            None
        })
        .unwrap();
        assert_eq!(term.last_cursor_offset_y, 2);

        // 视口在 sync_inline_frame 内部遇到尺寸变更时同样不得调用 cursor_position()
        term.surface.resize(120, 6);
        term.sync_inline_frame(&[], 3, |area, buf| {
            Paragraph::new("resized").render(area, buf);
            None
        })
        .unwrap();
        assert!(term.viewport_area().y + term.viewport_area().height <= 6);
        assert_eq!(
            term.surface().cursor_position_calls,
            1,
            "sync_inline_frame must never call cursor_position() inside begin_sync()"
        );
    }

    #[test]
    fn negotiates_keyboard_enhancement_flags_safely_across_terminals() {
        assert_eq!(
            recommended_keyboard_enhancement_flags(true, Some("kitty"), false),
            Some(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
            )
        );
        assert_eq!(
            recommended_keyboard_enhancement_flags(true, Some("iTerm.app"), true),
            Some(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
        assert_eq!(
            recommended_keyboard_enhancement_flags(false, Some("WarpTerminal"), false),
            Some(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
        assert_eq!(
            recommended_keyboard_enhancement_flags(false, Some("Apple_Terminal"), false),
            None
        );
        assert_eq!(
            recommended_keyboard_enhancement_flags(false, Some("iTerm.app"), true),
            None
        );
    }

    #[test]
    fn base64_and_clipboard_surface_encode_cleanly() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64("你好".as_bytes()), "5L2g5aW9");

        let mut ct = CrosstermSurface::new(Vec::new());
        ct.copy_to_clipboard("hello").unwrap();
        let seq = String::from_utf8(ct.out).unwrap();
        assert!(seq.contains("]52;c;aGVsbG8="), "{seq:?}");

        let mut ts = TestSurface::new(40, 10);
        ts.copy_to_clipboard("copied line").unwrap();
        assert_eq!(ts.clipboard_writes, vec!["copied line".to_owned()]);
    }

    #[test]
    fn osc52_enforces_byte_cap_tmux_and_gnu_screen_chunking() {
        let huge = "a".repeat(100_000);
        let seq = format_osc52_sequence(&huge, false, false);
        let b64 = seq
            .strip_prefix("\x1b]52;c;")
            .and_then(|s| s.strip_suffix('\x07'))
            .unwrap();
        assert!(b64.len() < 100_000, "b64 len={}", b64.len());

        let tmux = format_osc52_sequence("hi", true, false);
        assert!(tmux.starts_with("\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\"));

        let medium = "x".repeat(2_000);
        let screen = format_osc52_sequence(&medium, false, true);
        let chunks: Vec<&str> = screen.split("\x1b\\").filter(|s| !s.is_empty()).collect();
        assert!(chunks.len() > 1);
        for chunk in chunks {
            assert!(chunk.starts_with("\x1bP"));
            assert!(chunk.len() <= 762);
        }
    }
}
