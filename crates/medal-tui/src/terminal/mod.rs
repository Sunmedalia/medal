//! Inline 原生滚动终端抽象、同步帧双缓冲刷新、`Alt-Screen` 切换与异常安全 `TerminalGuard`。

mod inline;
mod surface;
#[cfg(test)]
mod tests;

use std::io::{self, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::queue;
use crossterm::style::{
    Attribute, Attributes, Color as CtColor, Print, ResetColor, SetAttributes, SetBackgroundColor,
    SetForegroundColor,
};
use crossterm::terminal::{
    Clear, ClearType, EnableLineWrap, EndSynchronizedUpdate, LeaveAlternateScreen,
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement,
};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

use crate::error::TuiError;

pub use inline::InlineTerminal;
pub use surface::{CrosstermSurface, TestSurface};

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
    if let Some(bg) = line.style.bg {
        // 原生回滚区先铺整行底色，再写正文，避免补空格影响复制或覆盖末列。
        queue!(
            out,
            SetBackgroundColor(map_color(bg)),
            Clear(ClearType::CurrentLine)
        )?;
        active = active.bg(bg);
    }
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
