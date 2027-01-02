//! GPUI terminal surface with off-thread VT parsing, bounded scrollback, cached row shaping,
//! merged background quads, complete modifier/mouse encoding, and smooth scrollback UX.

use crate::{
    runtime::pty::{PtyWriter, Shell},
    theme::MedalTheme,
    ui::primitives::utf16,
};
use alacritty_terminal::{
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point as CellPoint, Side},
    selection::{Selection, SelectionType},
    term::{Term, TermMode, cell::Flags, test::TermSize},
    vte::ansi::{ClearMode, CursorShape, Handler as _, Processor},
};
use gpui::{
    BorderStyle, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler,
    FocusHandle, Font, FontFeatures, FontStyle, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, KeyDownEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, Point, Render, ScrollWheelEvent, ShapedLine,
    Styled as _, TextRun, UTF16Selection, Window, canvas, div, fill, font, hsla, outline, point,
    px, size,
};
use gpui_terminal::{ColorPalette, mouse};
use std::{
    ops::Range,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const LINE_HEIGHT: Pixels = px(19.0);
const FONT_SIZE: Pixels = px(13.0);

/// Bounded scrollback history retained per terminal instance (cuts idle RAM ~75% vs 10k default).
pub(super) const TERMINAL_SCROLLBACK_LINES: usize = 2_500;

/// Maximum UI repaint cadence during sustained stdout bursts (~60 FPS).
const FRAME_COALESCE_INTERVAL: Duration = Duration::from_millis(16);

/// Debounce interval for `TIOCSWINSZ` PTY resize syscalls during drag-resizing.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(50);

/// Maximum raw PTY bytes parsed per mutex lock acquisition so UI paints never starve.
const MAX_PARSE_BATCH_BYTES: usize = 128 * 1024;

/// Maximum sanitized length for OSC terminal window titles.
const MAX_TERMINAL_TITLE_CHARS: usize = 120;

/// Sanitize an OSC 0/2 terminal title for single-line header display.
pub(super) fn sanitize_terminal_title(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_TERMINAL_TITLE_CHARS));
    let mut prev_space = true;
    let mut char_count = 0usize;

    for ch in raw.chars() {
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t')
                && !prev_space
                && char_count < MAX_TERMINAL_TITLE_CHARS
            {
                cleaned.push(' ');
                prev_space = true;
                char_count += 1;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && char_count < MAX_TERMINAL_TITLE_CHARS {
                cleaned.push(' ');
                prev_space = true;
                char_count += 1;
            }
        } else {
            if char_count >= MAX_TERMINAL_TITLE_CHARS {
                break;
            }
            cleaned.push(ch);
            prev_space = false;
            char_count += 1;
        }
    }

    cleaned.trim().to_owned()
}

struct TerminalEventProxy {
    input: PtyWriter,
    title: Arc<Mutex<Option<String>>>,
    title_dirty: Arc<AtomicBool>,
}

impl EventListener for TerminalEventProxy {
    fn send_event(&self, event: Event) {
        // Never give terminal escape sequences access to the system clipboard.
        match event {
            Event::PtyWrite(data) => {
                let _ = self.input.send(data.into_bytes());
            }
            Event::Title(raw) => {
                let sanitized = sanitize_terminal_title(&raw);
                let next = (!sanitized.is_empty()).then_some(sanitized);
                let mut guard = self.title.lock().unwrap_or_else(PoisonError::into_inner);
                if *guard != next {
                    *guard = next;
                    self.title_dirty.store(true, Ordering::Release);
                }
            }
            Event::ResetTitle => {
                let mut guard = self.title.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.take().is_some() {
                    self.title_dirty.store(true, Ordering::Release);
                }
            }
            _ => {}
        }
    }
}

struct SharedTermState {
    grid: Term<TerminalEventProxy>,
}

#[derive(Clone, Copy, PartialEq)]
struct CachedFontMetrics {
    scale_factor: f32,
    font_size: Pixels,
    cell_width: Pixels,
    line_height: Pixels,
}

/// Contiguous horizontal background rectangle merged across adjacent cells of equal color.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct BgRun {
    pub(super) start_col: usize,
    pub(super) col_count: usize,
    pub(super) color: Hsla,
}

/// Merge a cell's background color into `runs` when adjacent to a run of the same color.
pub(super) fn push_bg_cell(runs: &mut Vec<BgRun>, col: usize, width_cols: usize, color: Hsla) {
    if width_cols == 0 {
        return;
    }
    if let Some(last) = runs.last_mut()
        && last.start_col + last.col_count == col
        && last.color == color
    {
        last.col_count += width_cols;
        return;
    }
    runs.push(BgRun {
        start_col: col,
        col_count: width_cols,
        color,
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecorationKind {
    Underline,
    DoubleUnderline,
    Strikeout,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DecorationRun {
    start_col: usize,
    col_count: usize,
    color: Hsla,
    kind: DecorationKind,
}

fn push_decoration_cell(
    runs: &mut Vec<DecorationRun>,
    col: usize,
    width_cols: usize,
    color: Hsla,
    kind: DecorationKind,
) {
    if width_cols == 0 {
        return;
    }
    if let Some(last) = runs.last_mut()
        && last.start_col + last.col_count == col
        && last.color == color
        && last.kind == kind
    {
        last.col_count += width_cols;
        return;
    }
    runs.push(DecorationRun {
        start_col: col,
        col_count: width_cols,
        color,
        kind,
    });
}

struct TextSpanSpec {
    start_col: usize,
    next_col: usize,
    fg: Hsla,
    bold: bool,
    italic: bool,
    force_cell_width: bool,
    text: String,
}

struct ShapedSpan {
    start_col: usize,
    line: ShapedLine,
}

struct RowPlan {
    visual_row: usize,
    hash: u128,
    bg_runs: Vec<BgRun>,
    decorations: Vec<DecorationRun>,
    text_spans: Vec<TextSpanSpec>,
}

struct CachedRow {
    hash: u128,
    bg_runs: Vec<BgRun>,
    decorations: Vec<DecorationRun>,
    shaped_spans: Vec<ShapedSpan>,
}

#[derive(Clone, Copy)]
struct CursorOverlay {
    visual_row: usize,
    col: usize,
    width_cols: usize,
    shape: CursorShape,
}

/// Fast, zero-allocation 128-bit FNV-1a hasher for terminal row cache keys.
struct Fnv1a128(u128);

impl Fnv1a128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    const fn new() -> Self {
        Self(Self::OFFSET)
    }

    fn write_u32(&mut self, value: u32) {
        for byte in value.to_le_bytes() {
            self.0 ^= u128::from(byte);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn write_hsla(&mut self, color: Hsla) {
        self.write_u32(color.h.to_bits());
        self.write_u32(color.s.to_bits());
        self.write_u32(color.l.to_bits());
        self.write_u32(color.a.to_bits());
    }

    const fn finish(&self) -> u128 {
        self.0
    }
}

/// Accumulate fractional scroll wheel lines while preserving clamped remainders and resetting
/// stale residue on direction reversal.
pub(super) fn accumulate_scroll_lines(acc: &mut f32, delta_lines: f32) -> i32 {
    if !delta_lines.is_finite() {
        return 0;
    }
    if (*acc > 0.0 && delta_lines < 0.0) || (*acc < 0.0 && delta_lines > 0.0) {
        *acc = 0.0;
    }
    *acc += delta_lines;
    #[allow(clippy::cast_possible_truncation)]
    let whole = acc.trunc().clamp(-60.0, 60.0) as i32;
    #[allow(clippy::cast_precision_loss)]
    {
        *acc -= whole as f32;
    }
    whole
}

/// Compute cell grid coordinates and horizontal cell side (`Left` vs `Right` half) for accurate
/// forward and reverse mouse selection.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
pub(super) fn pixel_to_cell_and_side(
    pos: Point<Pixels>,
    origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    cols: usize,
    rows: usize,
) -> (CellPoint, Side) {
    let max_col = cols.saturating_sub(1);
    let max_row = i32::try_from(rows.saturating_sub(1)).unwrap_or(0);
    let cw = cell_width.max(px(1.0));
    let lh = line_height.max(px(1.0));

    let rel_x = pos.x - origin.x;
    let (col, side) = if rel_x <= px(0.0) {
        (0, Side::Left)
    } else {
        let col_f = rel_x / cw;
        let raw_col = col_f.floor() as usize;
        if raw_col >= cols {
            (max_col, Side::Right)
        } else if col_f.fract() >= 0.5 {
            (raw_col, Side::Right)
        } else {
            (raw_col, Side::Left)
        }
    };

    let rel_y = pos.y - origin.y;
    let row = if rel_y <= px(0.0) {
        0
    } else {
        ((rel_y / lh).floor() as i32).clamp(0, max_row)
    };

    (CellPoint::new(Line(row), Column(col)), side)
}

/// Compute xterm CSI modifier parameter: `1 + shift + 2*alt + 4*ctrl`.
const fn xterm_modifier_param(mods: Modifiers) -> u8 {
    1 + (mods.shift as u8) + ((mods.alt as u8) << 1) + ((mods.control as u8) << 2)
}

fn encode_csi_cursor_or_ss3(final_byte: char, mods: Modifiers, app_cursor: bool) -> Vec<u8> {
    let param = xterm_modifier_param(mods);
    if param == 1 {
        if app_cursor {
            format!("\x1bO{final_byte}").into_bytes()
        } else {
            format!("\x1b[{final_byte}").into_bytes()
        }
    } else {
        format!("\x1b[1;{param}{final_byte}").into_bytes()
    }
}

fn encode_csi_tilde(code: u8, mods: Modifiers) -> Vec<u8> {
    let param = xterm_modifier_param(mods);
    if param == 1 {
        format!("\x1b[{code}~").into_bytes()
    } else {
        format!("\x1b[{code};{param}~").into_bytes()
    }
}

fn encode_ss3_f1_f4(final_byte: char, mods: Modifiers) -> Vec<u8> {
    let param = xterm_modifier_param(mods);
    if param == 1 {
        format!("\x1bO{final_byte}").into_bytes()
    } else {
        format!("\x1b[1;{param}{final_byte}").into_bytes()
    }
}

fn encode_special_key(key: &str, mods: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    match key {
        "enter" => {
            if !mods.shift && !mods.alt && !mods.control {
                Some(b"\r".to_vec())
            } else if mods.alt && !mods.shift && !mods.control {
                Some(b"\x1b\r".to_vec())
            } else {
                let param = xterm_modifier_param(mods);
                Some(format!("\x1b[13;{param}u").into_bytes())
            }
        }
        "escape" => Some(if mods.alt {
            b"\x1b\x1b".to_vec()
        } else {
            b"\x1b".to_vec()
        }),
        "backspace" => Some(match (mods.control, mods.alt) {
            (false, false) => b"\x7f".to_vec(),
            (true, false) => b"\x08".to_vec(),
            (false, true) => b"\x1b\x7f".to_vec(),
            (true, true) => b"\x1b\x08".to_vec(),
        }),
        "tab" => {
            if mods.control {
                let param = xterm_modifier_param(mods);
                Some(format!("\x1b[9;{param}u").into_bytes())
            } else if mods.shift {
                Some(b"\x1b[Z".to_vec())
            } else if mods.alt {
                Some(b"\x1b\t".to_vec())
            } else {
                Some(b"\t".to_vec())
            }
        }
        "space" => {
            if mods.control {
                Some(if mods.alt {
                    b"\x1b\x00".to_vec()
                } else {
                    b"\x00".to_vec()
                })
            } else if mods.alt {
                Some(b"\x1b ".to_vec())
            } else {
                Some(b" ".to_vec())
            }
        }
        "up" => Some(encode_csi_cursor_or_ss3('A', mods, app_cursor)),
        "down" => Some(encode_csi_cursor_or_ss3('B', mods, app_cursor)),
        "right" => {
            if mods.alt && !mods.control && !mods.shift && !app_cursor {
                Some(b"\x1bf".to_vec())
            } else {
                Some(encode_csi_cursor_or_ss3('C', mods, app_cursor))
            }
        }
        "left" => {
            if mods.alt && !mods.control && !mods.shift && !app_cursor {
                Some(b"\x1bb".to_vec())
            } else {
                Some(encode_csi_cursor_or_ss3('D', mods, app_cursor))
            }
        }
        "home" => Some(encode_csi_cursor_or_ss3('H', mods, app_cursor)),
        "end" => Some(encode_csi_cursor_or_ss3('F', mods, app_cursor)),
        "insert" => Some(encode_csi_tilde(2, mods)),
        "delete" => Some(encode_csi_tilde(3, mods)),
        "pageup" => Some(encode_csi_tilde(5, mods)),
        "pagedown" => Some(encode_csi_tilde(6, mods)),
        "f1" => Some(encode_ss3_f1_f4('P', mods)),
        "f2" => Some(encode_ss3_f1_f4('Q', mods)),
        "f3" => Some(encode_ss3_f1_f4('R', mods)),
        "f4" => Some(encode_ss3_f1_f4('S', mods)),
        "f5" => Some(encode_csi_tilde(15, mods)),
        "f6" => Some(encode_csi_tilde(17, mods)),
        "f7" => Some(encode_csi_tilde(18, mods)),
        "f8" => Some(encode_csi_tilde(19, mods)),
        "f9" => Some(encode_csi_tilde(20, mods)),
        "f10" => Some(encode_csi_tilde(21, mods)),
        "f11" => Some(encode_csi_tilde(23, mods)),
        "f12" => Some(encode_csi_tilde(24, mods)),
        _ => None,
    }
}

fn encode_ctrl_key(key: &str, alt: bool) -> Option<Vec<u8>> {
    if key.len() != 1 {
        return None;
    }
    let byte = key.as_bytes()[0];
    let ctrl_byte = if byte.is_ascii_alphabetic() {
        Some(byte.to_ascii_uppercase() - b'@')
    } else {
        match byte {
            b'@' | b'2' => Some(0x00),
            b'[' | b'3' => Some(0x1b),
            b'\\' | b'4' => Some(0x1c),
            b']' | b'5' => Some(0x1d),
            b'^' | b'6' => Some(0x1e),
            b'_' | b'/' | b'-' | b'7' => Some(0x1f),
            b'?' | b'8' => Some(0x7f),
            _ => None,
        }
    }?;
    Some(if alt {
        vec![0x1b, ctrl_byte]
    } else {
        vec![ctrl_byte]
    })
}

/// Encode a GPUI [`Keystroke`] into standard VT/CSI/SS3 bytes honoring `Ctrl`/`Shift`/`Alt`
/// modifiers and `DECCKM` (`TermMode::APP_CURSOR`).
pub(super) fn encode_keystroke(k: &Keystroke, term_mode: TermMode) -> Option<Vec<u8>> {
    let mods = k.modifiers;
    let app_cursor = term_mode.contains(TermMode::APP_CURSOR);
    if let Some(bytes) = encode_special_key(k.key.as_str(), mods, app_cursor) {
        return Some(bytes);
    }
    if mods.control {
        return encode_ctrl_key(k.key.as_str(), mods.alt);
    }
    if mods.alt && k.key.len() == 1 {
        let byte = k.key.as_bytes()[0];
        if byte.is_ascii() {
            let out = if mods.shift {
                byte.to_ascii_uppercase()
            } else {
                byte
            };
            return Some(vec![0x1b, out]);
        }
    }
    if let Some(ch) = &k.key_char
        && !mods.alt
    {
        return Some(ch.as_bytes().to_vec());
    }
    if k.key.len() == 1 {
        let byte = k.key.as_bytes()[0];
        if byte.is_ascii() {
            let out = if mods.shift {
                byte.to_ascii_uppercase()
            } else {
                byte
            };
            return Some(vec![out]);
        }
    }
    if k.key.chars().count() == 1 && !mods.alt {
        return Some(k.key.as_bytes().to_vec());
    }
    None
}

fn mouse_button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Navigate(_) => None,
    }
}

fn encode_mouse_sequence(
    button_value: u8,
    pressed: bool,
    cell: CellPoint,
    mode: TermMode,
) -> Vec<u8> {
    let col = cell.column.0 + 1;
    let row = usize::try_from(cell.line.0.max(0)).unwrap_or(0) + 1;

    if mode.contains(TermMode::SGR_MOUSE) {
        let suffix = if pressed { 'M' } else { 'm' };
        format!("\x1b[<{button_value};{col};{row}{suffix}").into_bytes()
    } else {
        // Legacy X10 encoding clamps coordinates to 223 so `+ 32` fits in a single byte.
        let x10_btn = if pressed {
            button_value
        } else {
            // Preserve modifier bits while encoding release button code 3.
            (button_value & !0b11) | 3
        };
        let cb = 32u8.saturating_add(x10_btn);
        let cx = 32u8.saturating_add(u8::try_from(col.min(223)).unwrap_or(223));
        let cy = 32u8.saturating_add(u8::try_from(row.min(223)).unwrap_or(223));
        vec![0x1b, b'[', b'M', cb, cx, cy]
    }
}

fn encode_mouse_button(
    button: MouseButton,
    pressed: bool,
    cell: CellPoint,
    modifiers: Modifiers,
    term_mode: TermMode,
) -> Option<Vec<u8>> {
    if !term_mode
        .intersects(TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG)
    {
        return None;
    }
    let code = mouse_button_code(button)?;
    let mod_bits = mouse::encode_modifiers(modifiers.shift, modifiers.alt, modifiers.control);
    Some(encode_mouse_sequence(
        code | mod_bits,
        pressed,
        cell,
        term_mode,
    ))
}

fn encode_mouse_motion(
    pressed_button: Option<MouseButton>,
    cell: CellPoint,
    modifiers: Modifiers,
    term_mode: TermMode,
) -> Option<Vec<u8>> {
    let should_report = term_mode.contains(TermMode::MOUSE_MOTION)
        || (term_mode.contains(TermMode::MOUSE_DRAG) && pressed_button.is_some());
    if !should_report {
        return None;
    }
    let code = pressed_button.and_then(mouse_button_code).unwrap_or(3);
    let mod_bits = mouse::encode_modifiers(modifiers.shift, modifiers.alt, modifiers.control);
    Some(encode_mouse_sequence(
        32 | code | mod_bits,
        true,
        cell,
        term_mode,
    ))
}

fn encode_mouse_scroll(
    lines: i32,
    cell: CellPoint,
    modifiers: Modifiers,
    term_mode: TermMode,
) -> Option<Vec<u8>> {
    if lines == 0 {
        return None;
    }
    let mod_bits = mouse::encode_modifiers(modifiers.shift, modifiers.alt, modifiers.control);
    if !modifiers.shift
        && term_mode.intersects(
            TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG,
        )
    {
        let code = if lines > 0 { 64 } else { 65 };
        let step = encode_mouse_sequence(code | mod_bits, true, cell, term_mode);
        let repeat = usize::try_from(lines.unsigned_abs()).unwrap_or(1).min(10);
        let mut out = Vec::with_capacity(step.len() * repeat);
        for _ in 0..repeat {
            out.extend_from_slice(&step);
        }
        return Some(out);
    }
    if term_mode.contains(TermMode::ALT_SCREEN) {
        return mouse::scroll_report(lines, cell, mod_bits, term_mode);
    }
    None
}

pub(super) struct Terminal {
    shell: Shell,
    term: Arc<Mutex<SharedTermState>>,
    shared_title: Arc<Mutex<Option<String>>>,
    title_dirty: Arc<AtomicBool>,
    cached_title: Option<String>,
    cached_scroll_offset: usize,
    visible: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    awaiting_frame: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    wakeup_tx: async_channel::Sender<()>,
    owner: gpui::WeakEntity<super::InspectorView>,
    focus: FocusHandle,
    origin: Point<Pixels>,
    width: Pixels,
    metrics: Option<CachedFontMetrics>,
    grid_size: (u16, u16),
    initial_resize_sent: bool,
    row_cache: Vec<Option<CachedRow>>,
    palette: ColorPalette,
    dark: bool,
    preedit: String,
    scroll_delta: f32,
    pending_click_selection: Option<(CellPoint, Side)>,
    last_mouse_cell: Option<CellPoint>,
    pub(super) exited: bool,
    pump_task: Option<gpui::Task<()>>,
    resize_task: Option<gpui::Task<()>>,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.shell.reap();
    }
}

#[derive(Clone)]
struct ParserSync {
    visible: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    awaiting_frame: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    exited_flag: Arc<AtomicBool>,
}

impl ParserSync {
    fn new() -> Self {
        Self {
            visible: Arc::new(AtomicBool::new(true)),
            dirty: Arc::new(AtomicBool::new(false)),
            awaiting_frame: Arc::new(AtomicBool::new(false)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            exited_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

fn spawn_vt_parser_thread(
    output: async_channel::Receiver<Vec<u8>>,
    term: Arc<Mutex<SharedTermState>>,
    sync: ParserSync,
    wakeup_tx: async_channel::Sender<()>,
) {
    let _ = std::thread::Builder::new()
        .name("medal-pty-vt".to_owned())
        .spawn(move || {
            let mut parser: Processor = Processor::new();
            let mut batch: Vec<Vec<u8>> = Vec::with_capacity(8);
            while !sync.stop_flag.load(Ordering::Acquire) {
                let Ok(first) = output.recv_blocking() else {
                    break;
                };
                if sync.stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let mut batch_bytes = first.len();
                batch.clear();
                batch.push(first);
                while batch_bytes < MAX_PARSE_BATCH_BYTES {
                    let Ok(more) = output.try_recv() else {
                        break;
                    };
                    batch_bytes = batch_bytes.saturating_add(more.len());
                    batch.push(more);
                }
                {
                    let mut guard = term.lock().unwrap_or_else(PoisonError::into_inner);
                    for chunk in &batch {
                        parser.advance(&mut guard.grid, chunk);
                    }
                }
                sync.dirty.store(true, Ordering::Release);
                if sync.visible.load(Ordering::Acquire)
                    && !sync.awaiting_frame.load(Ordering::Acquire)
                {
                    let _ = wakeup_tx.try_send(());
                }
            }
            sync.exited_flag.store(true, Ordering::Release);
            let _ = wakeup_tx.try_send(());
        });
}

impl Terminal {
    pub(super) fn new(
        shell: Shell,
        output: async_channel::Receiver<Vec<u8>>,
        owner: gpui::WeakEntity<super::InspectorView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let shared_title = Arc::new(Mutex::new(None));
        let title_dirty = Arc::new(AtomicBool::new(false));
        let config = alacritty_terminal::term::Config {
            scrolling_history: TERMINAL_SCROLLBACK_LINES,
            ..alacritty_terminal::term::Config::default()
        };
        let grid = Term::new(
            config,
            &TermSize::new(80, 24),
            TerminalEventProxy {
                input: shell.input.clone(),
                title: Arc::clone(&shared_title),
                title_dirty: Arc::clone(&title_dirty),
            },
        );
        let term = Arc::new(Mutex::new(SharedTermState { grid }));
        let sync = ParserSync::new();
        let visible = Arc::clone(&sync.visible);
        let dirty = Arc::clone(&sync.dirty);
        let awaiting_frame = Arc::clone(&sync.awaiting_frame);
        let stop_flag = Arc::clone(&sync.stop_flag);
        let pump_sync = sync.clone();
        let (wakeup_tx, wakeup_rx) = async_channel::bounded::<()>(1);

        spawn_vt_parser_thread(output, Arc::clone(&term), sync, wakeup_tx.clone());

        let pump_task = Self::spawn_pump_task(wakeup_rx, pump_sync, owner.clone(), cx);

        Self {
            shell,
            term,
            shared_title,
            title_dirty,
            cached_title: None,
            cached_scroll_offset: 0,
            visible,
            dirty,
            awaiting_frame,
            stop_flag,
            wakeup_tx,
            owner,
            focus: cx.focus_handle(),
            origin: Point::default(),
            width: px(8.0),
            metrics: None,
            grid_size: (80, 24),
            initial_resize_sent: false,
            row_cache: Vec::new(),
            palette: terminal_palette(false),
            dark: false,
            preedit: String::new(),
            scroll_delta: 0.0,
            pending_click_selection: None,
            last_mouse_cell: None,
            exited: false,
            pump_task: Some(pump_task),
            resize_task: None,
        }
    }

    fn spawn_pump_task(
        wakeup_rx: async_channel::Receiver<()>,
        pump_sync: ParserSync,
        pump_owner: gpui::WeakEntity<super::InspectorView>,
        cx: &mut Context<Self>,
    ) -> gpui::Task<()> {
        cx.spawn(async move |weak, cx| {
            let mut last_notify: Option<Instant> = None;
            loop {
                if pump_sync.exited_flag.load(Ordering::Acquire) {
                    break;
                }
                if wakeup_rx.recv().await.is_err() {
                    break;
                }
                if pump_sync.exited_flag.load(Ordering::Acquire) {
                    break;
                }
                if let Some(prev) = last_notify {
                    let remaining = FRAME_COALESCE_INTERVAL.saturating_sub(prev.elapsed());
                    if !remaining.is_zero() {
                        cx.background_executor().timer(remaining).await;
                    }
                }
                if pump_sync.exited_flag.load(Ordering::Acquire) {
                    break;
                }
                if !pump_sync.visible.load(Ordering::Acquire) {
                    continue;
                }
                pump_sync.awaiting_frame.store(true, Ordering::Release);
                last_notify = Some(Instant::now());
                let res = weak.update(cx, |view, cx| {
                    let header_changed = view.sync_header_meta();
                    cx.notify();
                    header_changed
                });
                match res {
                    Ok(true) => {
                        let _ = pump_owner.update(cx, |_, cx| cx.notify());
                    }
                    Ok(false) => {}
                    Err(_) => return,
                }
            }
            let _ = weak.update(cx, |view, cx| {
                view.shell.reap();
                view.exited = true;
                let _ = view.sync_header_meta();
                cx.notify();
            });
            let _ = pump_owner.update(cx, |_, cx| cx.notify());
        })
    }

    pub(super) fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.pump_task = None;
        self.resize_task = None;
        self.shell.reap();
        self.exited = true;
        self.row_cache.clear();
        let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
        guard.grid.grid_mut().clear_history();
    }

    /// Terminate the running shell process while keeping the exited surface visible for inspection.
    #[allow(dead_code)]
    pub(super) fn kill(&mut self, cx: &mut Context<Self>) {
        self.stop_flag.store(true, Ordering::Release);
        self.pump_task = None;
        self.resize_task = None;
        self.shell.reap();
        self.exited = true;
        cx.notify();
        self.notify_owner(cx);
    }

    /// Clear the visible viewport, scrollback history, and any active text selection (`Cmd+K`).
    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        {
            let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
            guard.grid.scroll_display(Scroll::Bottom);
            guard.grid.clear_screen(ClearMode::All);
            guard.grid.clear_screen(ClearMode::Saved);
            guard.grid.selection = None;
        }
        self.pending_click_selection = None;
        self.cached_scroll_offset = 0;
        self.row_cache.clear();
        cx.notify();
        self.notify_owner(cx);
    }

    /// Toggle whether the terminal is currently visible on screen.
    ///
    /// While hidden, off-thread VT parsing continues silently with zero UI redraws.
    pub(super) fn set_visible(&self, visible: bool) {
        let was_visible = self.visible.swap(visible, Ordering::AcqRel);
        if visible && !was_visible {
            self.awaiting_frame.store(false, Ordering::Release);
            if self.dirty.load(Ordering::Acquire) {
                let _ = self.wakeup_tx.try_send(());
            }
        }
    }

    pub(super) fn is_composing(&self) -> bool {
        !self.preedit.is_empty()
    }

    pub(super) fn is_focused(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
    }

    pub(super) fn focus(&self, window: &mut Window) {
        window.focus(&self.focus);
    }

    /// Latest sanitized OSC window title emitted by the shell or foreground command.
    pub(super) fn title(&self) -> Option<&str> {
        self.cached_title.as_deref()
    }

    /// Number of scrollback lines scrolled above the live bottom of the terminal.
    #[allow(dead_code)]
    pub(super) const fn scroll_offset(&self) -> usize {
        self.cached_scroll_offset
    }

    /// Jump scrollback back to the live bottom and notify both terminal and inspector header.
    #[allow(dead_code)]
    pub(super) fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        let changed = {
            let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
            let before = guard.grid.grid().display_offset();
            guard.grid.scroll_display(Scroll::Bottom);
            before != 0
        };
        if changed || self.cached_scroll_offset != 0 {
            self.cached_scroll_offset = 0;
            cx.notify();
            self.notify_owner(cx);
        }
    }

    fn notify_owner(&self, cx: &mut Context<Self>) {
        let owner = self.owner.clone();
        cx.defer(move |cx| {
            let _ = owner.update(cx, |_, cx| cx.notify());
        });
    }

    fn sync_header_meta(&mut self) -> bool {
        let mut changed = false;
        if self.title_dirty.swap(false, Ordering::AcqRel) {
            let next = self
                .shared_title
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if self.cached_title != next {
                self.cached_title = next;
                changed = true;
            }
        }
        let offset = self
            .term
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .grid
            .grid()
            .display_offset();
        if self.cached_scroll_offset != offset {
            self.cached_scroll_offset = offset;
            changed = true;
        }
        changed
    }

    /// Send raw protocol bytes (mouse/wheel/focus reports) without disturbing scrollback/selection.
    fn send_raw(&self, data: Vec<u8>) {
        let _ = self.shell.input.send(data);
    }

    /// Send interactive user input, snapping scrollback to bottom and clearing selection.
    fn send_user_input(&mut self, data: Vec<u8>, cx: &mut Context<Self>) {
        let scroll_changed = {
            let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
            let before = guard.grid.grid().display_offset();
            guard.grid.scroll_display(Scroll::Bottom);
            guard.grid.selection = None;
            before != 0
        };
        self.pending_click_selection = None;
        let _ = self.shell.input.send(data);
        if scroll_changed || self.cached_scroll_offset != 0 {
            self.cached_scroll_offset = 0;
            self.notify_owner(cx);
        }
        cx.notify();
    }

    fn scroll_local(&mut self, scroll: Scroll, cx: &mut Context<Self>) {
        let offset = {
            let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
            guard.grid.scroll_display(scroll);
            guard.grid.grid().display_offset()
        };
        if self.cached_scroll_offset != offset {
            self.cached_scroll_offset = offset;
            self.notify_owner(cx);
        }
        cx.notify();
    }

    fn schedule_pty_resize(&mut self, rows: u16, cols: u16, cx: &mut Context<Self>) {
        let resizer = self.shell.resizer();
        if !self.initial_resize_sent {
            self.initial_resize_sent = true;
            cx.background_executor()
                .spawn(async move {
                    resizer.resize(rows, cols);
                })
                .detach();
            return;
        }
        self.resize_task = Some(cx.spawn(async move |_weak, cx| {
            cx.background_executor().timer(RESIZE_DEBOUNCE).await;
            cx.background_executor()
                .spawn(async move {
                    resizer.resize(rows, cols);
                })
                .await;
        }));
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        let mods = k.modifiers;
        if !self.preedit.is_empty() {
            if matches!(k.key.as_str(), "escape" | "enter" | "tab") {
                cx.stop_propagation();
            }
            return;
        }
        if mods.platform {
            match k.key.as_str() {
                "c" => {
                    let selected = self
                        .term
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .grid
                        .selection_to_string();
                    if let Some(text) = selected {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        let bracketed = self
                            .term
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .grid
                            .mode()
                            .contains(TermMode::BRACKETED_PASTE);
                        self.send_user_input(paste(&text, bracketed), cx);
                    }
                }
                "k" => {
                    self.clear(cx);
                }
                _ => return,
            }
            cx.stop_propagation();
            return;
        }

        let term_mode = *self
            .term
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .grid
            .mode();

        // Local scrollback shortcuts when on the normal screen buffer.
        if mods.shift && !mods.control && !mods.alt && !term_mode.contains(TermMode::ALT_SCREEN) {
            match k.key.as_str() {
                "pageup" => {
                    self.scroll_local(Scroll::PageUp, cx);
                    cx.stop_propagation();
                    return;
                }
                "pagedown" => {
                    self.scroll_local(Scroll::PageDown, cx);
                    cx.stop_propagation();
                    return;
                }
                "home" => {
                    self.scroll_local(Scroll::Top, cx);
                    cx.stop_propagation();
                    return;
                }
                "end" => {
                    self.scroll_local(Scroll::Bottom, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        // Printable text (including Option-composed symbols like `|`, `\`, `[`, `]`, `{`, `}`,
        // `~`, `@` on non-US macOS layouts and IME input) goes through GPUI's native
        // `NSTextInputClient` path.
        if !mods.control && k.key_char.is_some() && (k.key.chars().count() == 1 || k.key == "space")
        {
            return;
        }

        if let Some(data) = encode_keystroke(k, term_mode) {
            self.send_user_input(data, cx);
        }
        cx.stop_propagation();
    }

    fn grid_dims_and_offset(&self) -> (usize, usize, usize, TermMode) {
        let guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
        (
            guard.grid.columns(),
            guard.grid.screen_lines(),
            guard.grid.grid().display_offset(),
            *guard.grid.mode(),
        )
    }

    fn viewport_cell_and_side(&self, pos: Point<Pixels>) -> (CellPoint, Side, usize, TermMode) {
        let (cols, rows, offset, mode) = self.grid_dims_and_offset();
        let (cell, side) =
            pixel_to_cell_and_side(pos, self.origin, self.width, LINE_HEIGHT, cols, rows);
        (cell, side, offset, mode)
    }

    fn selection_point(cell: CellPoint, display_offset: usize) -> CellPoint {
        let mut p = cell;
        p.line.0 -= i32::try_from(display_offset).unwrap_or(0);
        p
    }

    fn handle_mouse_down(
        &mut self,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus(window);
        let (cell, side, offset, mode) = self.viewport_cell_and_side(e.position);

        if !e.modifiers.shift
            && let Some(data) = encode_mouse_button(e.button, true, cell, e.modifiers, mode)
        {
            self.last_mouse_cell = Some(cell);
            self.send_raw(data);
            return;
        }

        if e.button != MouseButton::Left {
            return;
        }

        let sel_point = Self::selection_point(cell, offset);
        let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
        match e.click_count {
            1 => {
                // Single click focuses and clears any stale selection without leaving a 1-cell
                // selection stuck on screen; actual selection activates once dragging begins.
                let had_selection = guard.grid.selection.take().is_some();
                drop(guard);
                self.pending_click_selection = Some((sel_point, side));
                if had_selection {
                    cx.notify();
                }
            }
            2 => {
                self.pending_click_selection = None;
                guard.grid.selection =
                    Some(Selection::new(SelectionType::Semantic, sel_point, side));
                drop(guard);
                cx.notify();
            }
            _ => {
                self.pending_click_selection = None;
                guard.grid.selection = Some(Selection::new(SelectionType::Lines, sel_point, side));
                drop(guard);
                cx.notify();
            }
        }
    }

    fn handle_mouse_move(&mut self, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        let (cell, side, offset, mode) = self.viewport_cell_and_side(e.position);

        if !e.modifiers.shift
            && let Some(data) = encode_mouse_motion(e.pressed_button, cell, e.modifiers, mode)
        {
            if self.last_mouse_cell != Some(cell) {
                self.last_mouse_cell = Some(cell);
                self.send_raw(data);
            }
            return;
        }

        if !e.dragging() {
            return;
        }

        let sel_point = Self::selection_point(cell, offset);
        if let Some((anchor_point, anchor_side)) = self.pending_click_selection {
            if anchor_point == sel_point && anchor_side == side {
                return;
            }
            self.pending_click_selection = None;
            let mut sel = Selection::new(SelectionType::Simple, anchor_point, anchor_side);
            sel.update(sel_point, side);
            self.term
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .grid
                .selection = Some(sel);
            cx.notify();
            return;
        }

        let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sel) = &mut guard.grid.selection {
            sel.update(sel_point, side);
            drop(guard);
            cx.notify();
        }
    }

    fn handle_mouse_up(&mut self, e: &MouseUpEvent, _cx: &mut Context<Self>) {
        if e.button == MouseButton::Left {
            self.pending_click_selection = None;
        }
        let (cell, _side, _offset, mode) = self.viewport_cell_and_side(e.position);
        if !e.modifiers.shift
            && let Some(data) = encode_mouse_button(e.button, false, cell, e.modifiers, mode)
        {
            self.send_raw(data);
        }
    }

    fn handle_scroll_wheel(&mut self, e: &ScrollWheelEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let delta_lines = e.delta.pixel_delta(LINE_HEIGHT).y / LINE_HEIGHT;
        let lines = accumulate_scroll_lines(&mut self.scroll_delta, delta_lines);
        if lines == 0 {
            return;
        }
        let (cell, _side, _offset, mode) = self.viewport_cell_and_side(e.position);
        if let Some(data) = encode_mouse_scroll(lines, cell, e.modifiers, mode) {
            self.send_raw(data);
        } else {
            self.scroll_local(Scroll::Delta(lines), cx);
        }
    }

    fn resolve_font_metrics(&mut self, base: &Font, window: &Window) -> CachedFontMetrics {
        let scale_factor = window.scale_factor();
        if let Some(cached) = self.metrics
            && (cached.scale_factor - scale_factor).abs() < f32::EPSILON
            && cached.font_size == FONT_SIZE
        {
            return cached;
        }
        let run = TextRun {
            len: 1,
            font: base.clone(),
            color: self.palette.foreground(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let cell_width = window
            .text_system()
            .shape_line("M".into(), FONT_SIZE, &[run], None)
            .width
            .max(px(1.0));
        let metrics = CachedFontMetrics {
            scale_factor,
            font_size: FONT_SIZE,
            cell_width,
            line_height: LINE_HEIGHT,
        };
        self.metrics = Some(metrics);
        self.width = cell_width;
        self.row_cache.clear();
        metrics
    }

    #[allow(
        clippy::too_many_lines,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.origin = bounds.origin;
        self.dirty.store(false, Ordering::Release);

        let mut base = font(MedalTheme::mono_font());
        base.features = FontFeatures::disable_ligatures();
        let metrics = self.resolve_font_metrics(&base, window);
        let cell_w = metrics.cell_width;
        let line_h = metrics.line_height;

        if bounds.size.width >= px(20.0) && bounds.size.height >= px(20.0) {
            let cols = ((bounds.size.width / cell_w) as u16).max(2);
            let rows = ((bounds.size.height / line_h) as u16).max(1);
            if self.grid_size != (cols, rows) {
                self.grid_size = (cols, rows);
                self.row_cache.clear();
                {
                    let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.grid.resize(TermSize::new(cols.into(), rows.into()));
                }
                self.schedule_pty_resize(rows, cols, cx);
            }
        }

        let focused = self.focus.is_focused(window);
        let default_bg = self.palette.background();
        let cursor_color = self.palette.cursor();
        let cursor_text_color = self.palette.background();

        // Snapshot dirty row plans under a brief lock so CoreText shaping and GPU painting never
        // contend with the off-thread VT parser.
        let (screen_lines, display_offset, dirty_plans, cursor_overlay, preedit_cursor_pos) = {
            let guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
            let term = &guard.grid;
            let cols = term.columns();
            let screen_lines = term.screen_lines();
            let content = term.renderable_content();
            let display_offset = content.display_offset;
            let cursor = content.cursor;
            let selection = content.selection;
            let colors = content.colors;
            let raw_grid = term.grid();

            if self.row_cache.len() != screen_lines {
                self.row_cache.resize_with(screen_lines, || None);
            }

            let cursor_visual_row =
                usize::try_from(cursor.point.line.0 + i32::try_from(display_offset).unwrap_or(0))
                    .ok()
                    .filter(|&r| r < screen_lines);

            let effective_cursor_shape = if cursor.shape == CursorShape::Hidden {
                CursorShape::Hidden
            } else if focused {
                cursor.shape
            } else {
                CursorShape::HollowBlock
            };

            let cursor_is_wide = cursor_visual_row.is_some_and(|_| {
                cursor.point.column.0 < cols
                    && raw_grid[cursor.point.line][cursor.point.column]
                        .flags
                        .contains(Flags::WIDE_CHAR)
            });

            let cursor_overlay = cursor_visual_row.and_then(|vrow| {
                if matches!(
                    effective_cursor_shape,
                    CursorShape::Beam | CursorShape::Underline | CursorShape::HollowBlock
                ) {
                    Some(CursorOverlay {
                        visual_row: vrow,
                        col: cursor.point.column.0,
                        width_cols: if cursor_is_wide { 2 } else { 1 },
                        shape: effective_cursor_shape,
                    })
                } else {
                    None
                }
            });

            let preedit_cursor_pos = if focused && !self.preedit.is_empty() && screen_lines > 0 {
                let raw_row = cursor.point.line.0 + i32::try_from(display_offset).unwrap_or(0);
                let clamped_row = usize::try_from(raw_row.max(0))
                    .unwrap_or(0)
                    .min(screen_lines.saturating_sub(1));
                Some((clamped_row, cursor.point.column.0))
            } else {
                None
            };

            let mut dirty_plans: Vec<RowPlan> = Vec::new();
            let offset_i32 = i32::try_from(display_offset).unwrap_or(0);

            for visual_row in 0..screen_lines {
                let grid_line = Line(i32::try_from(visual_row).unwrap_or(0) - offset_i32);
                let row = &raw_grid[grid_line];

                let block_cursor_col = if effective_cursor_shape == CursorShape::Block
                    && cursor_visual_row == Some(visual_row)
                {
                    Some(cursor.point.column.0)
                } else {
                    None
                };

                // Fast 128-bit row fingerprint check: unchanged rows skip plan building & shaping.
                let mut hasher = Fnv1a128::new();
                hasher.write_u32(u32::try_from(cols).unwrap_or(0));
                hasher.write_u32(u32::from(self.dark));
                hasher.write_u32(
                    block_cursor_col
                        .and_then(|c| u32::try_from(c).ok())
                        .unwrap_or(u32::MAX),
                );
                hasher.write_u32(u32::from(cursor_is_wide));

                for col in 0..cols {
                    let cell = &row[Column(col)];
                    let point_cell = CellPoint::new(grid_line, Column(col));
                    let selected = selection.is_some_and(|s| s.contains(point_cell));
                    let on_block_cursor = block_cursor_col.is_some_and(|cc| {
                        col == cc || (cursor_is_wide && col == cc.saturating_add(1))
                    });
                    let (fg, bg) = resolve_cell_colors(
                        cell,
                        &self.palette,
                        colors,
                        self.dark,
                        selected,
                        on_block_cursor,
                        cursor_text_color,
                        cursor_color,
                    );
                    hasher.write_u32(u32::from(cell.c));
                    hasher.write_u32(u32::from(cell.flags.bits()));
                    hasher.write_hsla(fg);
                    hasher.write_hsla(bg);
                    if let Some(extra) = cell.zerowidth() {
                        hasher.write_u32(u32::try_from(extra.len()).unwrap_or(0));
                        for &zw in extra {
                            hasher.write_u32(u32::from(zw));
                        }
                    }
                }
                let row_hash = hasher.finish();

                if self.row_cache[visual_row]
                    .as_ref()
                    .is_some_and(|cached| cached.hash == row_hash)
                {
                    continue;
                }

                // Cache miss: build merged background runs, decorations, and text spans.
                let mut bg_runs: Vec<BgRun> = Vec::new();
                let mut decorations: Vec<DecorationRun> = Vec::new();
                let mut text_spans: Vec<TextSpanSpec> = Vec::new();
                let mut pending: Option<TextSpanSpec> = None;

                let flush_pending =
                    |pending: &mut Option<TextSpanSpec>, out: &mut Vec<TextSpanSpec>| {
                        if let Some(span) = pending.take()
                            && !span.text.is_empty()
                        {
                            out.push(span);
                        }
                    };

                for col in 0..cols {
                    let cell = &row[Column(col)];
                    let point_cell = CellPoint::new(grid_line, Column(col));
                    let selected = selection.is_some_and(|s| s.contains(point_cell));
                    let on_block_cursor = block_cursor_col.is_some_and(|cc| {
                        col == cc || (cursor_is_wide && col == cc.saturating_add(1))
                    });

                    let (fg, bg) = resolve_cell_colors(
                        cell,
                        &self.palette,
                        colors,
                        self.dark,
                        selected,
                        on_block_cursor,
                        cursor_text_color,
                        cursor_color,
                    );

                    if bg != default_bg {
                        push_bg_cell(&mut bg_runs, col, 1, bg);
                    }

                    if cell.flags.contains(Flags::DOUBLE_UNDERLINE) {
                        push_decoration_cell(
                            &mut decorations,
                            col,
                            1,
                            fg,
                            DecorationKind::DoubleUnderline,
                        );
                    } else if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                        push_decoration_cell(
                            &mut decorations,
                            col,
                            1,
                            fg,
                            DecorationKind::Underline,
                        );
                    }
                    if cell.flags.contains(Flags::STRIKEOUT) {
                        push_decoration_cell(
                            &mut decorations,
                            col,
                            1,
                            fg,
                            DecorationKind::Strikeout,
                        );
                    }

                    if cell.c == ' '
                        || cell
                            .flags
                            .intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER)
                    {
                        flush_pending(&mut pending, &mut text_spans);
                        continue;
                    }

                    let bold = cell.flags.contains(Flags::BOLD);
                    let italic = cell.flags.contains(Flags::ITALIC);
                    let is_wide = cell.flags.contains(Flags::WIDE_CHAR);
                    let extra = cell.zerowidth();
                    let has_zerowidth = extra.is_some_and(|z| !z.is_empty());
                    // Batch printable ASCII cells into grid-locked runs; place non-ASCII
                    // (box-drawing, powerline, fallback symbols, emoji), combining marks, and wide
                    // CJK glyphs at exact mathematical column offsets to prevent horizontal drift.
                    let batchable_ascii = !is_wide && !has_zerowidth && cell.c.is_ascii_graphic();

                    let can_append = batchable_ascii
                        && pending.as_ref().is_some_and(|r| {
                            r.force_cell_width
                                && r.next_col == col
                                && r.fg == fg
                                && r.bold == bold
                                && r.italic == italic
                        });

                    if !can_append {
                        flush_pending(&mut pending, &mut text_spans);
                        pending = Some(TextSpanSpec {
                            start_col: col,
                            next_col: col,
                            fg,
                            bold,
                            italic,
                            force_cell_width: batchable_ascii,
                            text: String::new(),
                        });
                    }

                    if let Some(span) = &mut pending {
                        span.text.push(cell.c);
                        if let Some(zw) = extra {
                            span.text.extend(zw);
                        }
                        span.next_col = col + if is_wide { 2 } else { 1 };
                        if !batchable_ascii {
                            flush_pending(&mut pending, &mut text_spans);
                        }
                    }
                }
                flush_pending(&mut pending, &mut text_spans);

                dirty_plans.push(RowPlan {
                    visual_row,
                    hash: row_hash,
                    bg_runs,
                    decorations,
                    text_spans,
                });
            }

            (
                screen_lines,
                display_offset,
                dirty_plans,
                cursor_overlay,
                preedit_cursor_pos,
            )
        };

        // Shape only the rows that actually changed since last frame.
        for plan in dirty_plans {
            let mut shaped_spans = Vec::with_capacity(plan.text_spans.len());
            for span in plan.text_spans {
                let mut face = base.clone();
                if span.bold {
                    face.weight = FontWeight::BOLD;
                }
                if span.italic {
                    face.style = FontStyle::Italic;
                }
                let tr = TextRun {
                    len: span.text.len(),
                    font: face,
                    color: span.fg,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let forced = span.force_cell_width.then_some(cell_w);
                let shaped =
                    window
                        .text_system()
                        .shape_line(span.text.into(), FONT_SIZE, &[tr], forced);
                shaped_spans.push(ShapedSpan {
                    start_col: span.start_col,
                    line: shaped,
                });
            }
            if let Some(slot) = self.row_cache.get_mut(plan.visual_row) {
                *slot = Some(CachedRow {
                    hash: plan.hash,
                    bg_runs: plan.bg_runs,
                    decorations: plan.decorations,
                    shaped_spans,
                });
            }
        }

        // Paint all visible rows from cache (backgrounds -> text -> decorations).
        for (visual_row, maybe_row) in self.row_cache.iter().take(screen_lines).enumerate() {
            let Some(cached) = maybe_row else {
                continue;
            };
            let row_y = line_h * visual_row as f32;
            for bg in &cached.bg_runs {
                let pos = self.origin + point(cell_w * bg.start_col as f32, row_y);
                window.paint_quad(fill(
                    Bounds::new(pos, size(cell_w * bg.col_count as f32, line_h)),
                    bg.color,
                ));
            }
            for span in &cached.shaped_spans {
                let pos = self.origin + point(cell_w * span.start_col as f32, row_y);
                let _ = span.line.paint(pos, line_h, window, cx);
            }
            for dec in &cached.decorations {
                let x = cell_w * dec.start_col as f32;
                let w = cell_w * dec.col_count as f32;
                match dec.kind {
                    DecorationKind::Underline => {
                        window.paint_quad(fill(
                            Bounds::new(
                                self.origin + point(x, row_y + line_h - px(2.0)),
                                size(w, px(1.0)),
                            ),
                            dec.color,
                        ));
                    }
                    DecorationKind::DoubleUnderline => {
                        window.paint_quad(fill(
                            Bounds::new(
                                self.origin + point(x, row_y + line_h - px(3.0)),
                                size(w, px(1.0)),
                            ),
                            dec.color,
                        ));
                        window.paint_quad(fill(
                            Bounds::new(
                                self.origin + point(x, row_y + line_h - px(1.0)),
                                size(w, px(1.0)),
                            ),
                            dec.color,
                        ));
                    }
                    DecorationKind::Strikeout => {
                        window.paint_quad(fill(
                            Bounds::new(
                                self.origin + point(x, row_y + line_h * 0.5),
                                size(w, px(1.0)),
                            ),
                            dec.color,
                        ));
                    }
                }
            }
        }

        // Paint non-block cursor overlays (Beam, Underline, HollowBlock / unfocused outline).
        if let Some(ov) = cursor_overlay {
            let cursor_origin =
                self.origin + point(cell_w * ov.col as f32, line_h * ov.visual_row as f32);
            let cursor_w = cell_w * ov.width_cols as f32;
            match ov.shape {
                CursorShape::HollowBlock => {
                    window.paint_quad(outline(
                        Bounds::new(cursor_origin, size(cursor_w, line_h)),
                        cursor_color,
                        BorderStyle::Solid,
                    ));
                }
                CursorShape::Beam => {
                    window.paint_quad(fill(
                        Bounds::new(cursor_origin, size(px(2.0), line_h)),
                        cursor_color,
                    ));
                }
                CursorShape::Underline => {
                    window.paint_quad(fill(
                        Bounds::new(
                            cursor_origin + point(px(0.0), line_h - px(2.0)),
                            size(cursor_w, px(2.0)),
                        ),
                        cursor_color,
                    ));
                }
                CursorShape::Block | CursorShape::Hidden => {}
            }
        }

        // Paint active IME preedit on top of the cursor with an opaque background so CJK
        // composition never collides with underlying terminal cells, clamped to visible rows.
        if let Some((vrow, col)) = preedit_cursor_pos {
            let preedit_origin = self.origin + point(cell_w * col as f32, line_h * vrow as f32);
            let run = TextRun {
                len: self.preedit.len(),
                font: base,
                color: self.palette.foreground(),
                background_color: None,
                underline: Some(gpui::UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(self.palette.foreground()),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let line = window.text_system().shape_line(
                self.preedit.clone().into(),
                FONT_SIZE,
                &[run],
                None,
            );
            window.paint_quad(fill(
                Bounds::new(preedit_origin, size(line.width.max(cell_w), line_h)),
                default_bg,
            ));
            let _ = line.paint(preedit_origin, line_h, window, cx);
        }

        if self.cached_scroll_offset != display_offset {
            self.cached_scroll_offset = display_offset;
            self.notify_owner(cx);
        }
        self.awaiting_frame.store(false, Ordering::Release);
        if self.dirty.load(Ordering::Acquire) && self.visible.load(Ordering::Acquire) {
            let _ = self.wakeup_tx.try_send(());
        }
    }
}

fn terminal_selection_bg(dark: bool) -> Hsla {
    if dark {
        hsla(0.0, 0.0, 0.34, 1.0)
    } else {
        hsla(0.0, 0.0, 0.88, 1.0)
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_cell_colors(
    cell: &alacritty_terminal::term::cell::Cell,
    palette: &ColorPalette,
    colors: &alacritty_terminal::term::color::Colors,
    dark: bool,
    selected: bool,
    on_block_cursor: bool,
    cursor_text_color: Hsla,
    cursor_color: Hsla,
) -> (Hsla, Hsla) {
    let mut fg = palette.resolve(cell.fg, colors);
    let mut bg = palette.resolve(cell.bg, colors);
    if cell.flags.contains(Flags::DIM) {
        fg.a *= 0.62;
    }
    if cell.flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if selected {
        let sel_bg = terminal_selection_bg(dark);
        bg = sel_bg;
        if (fg.l - sel_bg.l).abs() < 0.22 {
            fg = palette.foreground();
        }
    }
    if on_block_cursor {
        fg = cursor_text_color;
        bg = cursor_color;
    }
    (fg, bg)
}

fn terminal_palette(dark: bool) -> ColorPalette {
    if dark {
        return ColorPalette::builder()
            .background(23, 23, 23)
            .foreground(246, 246, 246)
            .cursor(246, 246, 246)
            .build();
    }
    ColorPalette::builder()
        .background(255, 255, 255)
        .foreground(22, 22, 22)
        .cursor(22, 22, 22)
        .green(4, 112, 71)
        .yellow(124, 102, 10)
        .blue(30, 77, 172)
        .magenta(135, 46, 134)
        .cyan(0, 102, 126)
        .bright_black(97, 97, 97)
        .bright_green(4, 130, 88)
        .bright_yellow(136, 111, 0)
        .bright_blue(37, 89, 203)
        .bright_magenta(156, 47, 162)
        .bright_cyan(0, 117, 142)
        .build()
}

fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    let clean = text.replace(['\x1b', '\0'], "");
    if bracketed {
        format!("\x1b[200~{clean}\x1b[201~").into_bytes()
    } else {
        clean.replace("\r\n", "\n").replace('\n', "\r").into_bytes()
    }
}

impl Render for Terminal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dark = cx
            .try_global::<MedalTheme>()
            .is_some_and(|theme| theme.is_dark);
        if dark != self.dark {
            self.dark = dark;
            self.palette = terminal_palette(dark);
            self.row_cache.clear();
        }
        let entity = cx.entity();
        let focus = self.focus.clone();
        div()
            .size_full()
            .overflow_hidden()
            .bg(self.palette.background())
            .p(px(6.0))
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::handle_mouse_down))
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                this.handle_mouse_move(e, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, e: &MouseUpEvent, _, cx| this.handle_mouse_up(e, cx)),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, e: &MouseUpEvent, _, cx| this.handle_mouse_up(e, cx)),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, e: &MouseUpEvent, _, cx| this.handle_mouse_up(e, cx)),
            )
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
                this.handle_scroll_wheel(e, cx);
            }))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, entity.clone()),
                            cx,
                        );
                        entity.update(cx, |view, cx| view.paint(bounds, window, cx));
                    },
                )
                .w_full()
                .flex_1()
                .min_h_0(),
            )
            .children(self.exited.then(|| {
                div()
                    .pt(px(4.0))
                    .text_size(MedalTheme::text_xs())
                    .text_color(self.palette.foreground().opacity(0.75))
                    .child("Shell exited · Open a new shell to continue")
            }))
    }
}

impl EntityInputHandler for Terminal {
    fn text_for_range(
        &mut self,
        r: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = utf16::range_from_utf16(&self.preedit, &r);
        *adjusted = Some(utf16::range_to_utf16(&self.preedit, &range));
        self.preedit.get(range).map(str::to_owned)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let n = self.preedit.encode_utf16().count();
        Some(UTF16Selection {
            range: n..n,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.preedit.is_empty()).then(|| 0..self.preedit.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.preedit.clear();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preedit.clear();
        self.send_user_input(text.as_bytes().to_vec(), cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !text.is_empty() {
            let mut guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.grid.grid().display_offset() > 0 {
                guard.grid.scroll_display(Scroll::Bottom);
            }
        }
        text.clone_into(&mut self.preedit);
        cx.notify();
    }

    #[allow(clippy::cast_precision_loss)]
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (p, offset, max_row) = {
            let guard = self.term.lock().unwrap_or_else(PoisonError::into_inner);
            (
                guard.grid.grid().cursor.point,
                guard.grid.grid().display_offset() as f32,
                guard.grid.screen_lines().saturating_sub(1) as f32,
            )
        };
        let row_y = (p.line.0 as f32 + offset).clamp(0.0, max_row);
        Some(Bounds::new(
            self.origin + point(self.width * p.column.0 as f32, LINE_HEIGHT * row_y),
            size(self.width, LINE_HEIGHT),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keystroke_encoder_covers_arrows_navigation_and_function_keys() {
        let normal = TermMode::empty();
        let app = TermMode::APP_CURSOR;

        assert_eq!(
            encode_keystroke(&Keystroke::parse("up").unwrap(), normal),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("up").unwrap(), app),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("ctrl-left").unwrap(), normal),
            Some(b"\x1b[1;5D".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("shift-right").unwrap(), app),
            Some(b"\x1b[1;2C".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("alt-left").unwrap(), normal),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("alt-left").unwrap(), app),
            Some(b"\x1b[1;3D".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("ctrl-shift-down").unwrap(), normal),
            Some(b"\x1b[1;6B".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("home").unwrap(), app),
            Some(b"\x1bOH".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("ctrl-home").unwrap(), normal),
            Some(b"\x1b[1;5H".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("shift-delete").unwrap(), normal),
            Some(b"\x1b[3;2~".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("ctrl-pageup").unwrap(), normal),
            Some(b"\x1b[5;5~".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("f1").unwrap(), normal),
            Some(b"\x1bOP".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("shift-f1").unwrap(), normal),
            Some(b"\x1b[1;2P".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("ctrl-f12").unwrap(), normal),
            Some(b"\x1b[24;5~".to_vec())
        );
    }

    #[test]
    fn keystroke_encoder_covers_enter_backspace_tab_and_ctrl_punct() {
        let normal = TermMode::empty();

        assert_eq!(
            encode_keystroke(&Keystroke::parse("enter").unwrap(), normal),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("shift-enter").unwrap(), normal),
            Some(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("alt-enter").unwrap(), normal),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("ctrl-backspace").unwrap(), normal),
            Some(b"\x08".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("alt-backspace").unwrap(), normal),
            Some(b"\x1b\x7f".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("shift-tab").unwrap(), normal),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("ctrl-/").unwrap(), normal),
            Some(vec![0x1f])
        );
        assert_eq!(
            encode_keystroke(&Keystroke::parse("ctrl--").unwrap(), normal),
            Some(vec![0x1f])
        );
        for (spec, expected) in [
            ("ctrl-2", 0x00),
            ("ctrl-3", 0x1b),
            ("ctrl-4", 0x1c),
            ("ctrl-5", 0x1d),
            ("ctrl-6", 0x1e),
            ("ctrl-7", 0x1f),
            ("ctrl-8", 0x7f),
        ] {
            assert_eq!(
                encode_keystroke(&Keystroke::parse(spec).unwrap(), normal),
                Some(vec![expected]),
                "mismatch for {spec}"
            );
        }
    }

    #[test]
    fn bg_run_merging_coalesces_adjacent_equal_colors_only() {
        let mut runs = Vec::new();
        let red = gpui::hsla(0.0, 0.8, 0.5, 1.0);
        let blue = gpui::hsla(0.6, 0.8, 0.5, 1.0);

        push_bg_cell(&mut runs, 0, 1, red);
        push_bg_cell(&mut runs, 1, 1, red);
        push_bg_cell(&mut runs, 2, 1, red);
        push_bg_cell(&mut runs, 3, 1, blue);
        push_bg_cell(&mut runs, 5, 1, blue); // gap at col 4

        assert_eq!(
            runs,
            vec![
                BgRun {
                    start_col: 0,
                    col_count: 3,
                    color: red,
                },
                BgRun {
                    start_col: 3,
                    col_count: 1,
                    color: blue,
                },
                BgRun {
                    start_col: 5,
                    col_count: 1,
                    color: blue,
                },
            ]
        );
    }

    #[test]
    fn scroll_accumulation_preserves_fractional_and_clamped_remainders() {
        let mut acc = 0.0;
        assert_eq!(accumulate_scroll_lines(&mut acc, 0.4), 0);
        assert_eq!(accumulate_scroll_lines(&mut acc, 0.4), 0);
        assert_eq!(accumulate_scroll_lines(&mut acc, 0.4), 1);
        assert!((acc - 0.2).abs() < 1e-4);

        // Direction reversal clears stale residue cleanly.
        assert_eq!(accumulate_scroll_lines(&mut acc, -1.5), -1);
        assert!((acc - (-0.5)).abs() < 1e-4);

        // Large burst clamps to 60 lines without discarding the excess.
        acc = 0.0;
        assert_eq!(accumulate_scroll_lines(&mut acc, 65.3), 60);
        assert!((acc - 5.3).abs() < 1e-4);
        assert_eq!(accumulate_scroll_lines(&mut acc, 0.0), 5);
    }

    #[test]
    fn pixel_to_cell_and_side_distinguishes_left_and_right_halves_for_reverse_drag() {
        let origin = point(px(10.0), px(20.0));
        let (p_left, side_left) = pixel_to_cell_and_side(
            point(px(22.0), px(45.0)),
            origin,
            px(10.0),
            px(20.0),
            80,
            24,
        );
        assert_eq!(p_left, CellPoint::new(Line(1), Column(1)));
        assert_eq!(side_left, Side::Left);

        let (p_right, side_right) = pixel_to_cell_and_side(
            point(px(28.0), px(45.0)),
            origin,
            px(10.0),
            px(20.0),
            80,
            24,
        );
        assert_eq!(p_right, CellPoint::new(Line(1), Column(1)));
        assert_eq!(side_right, Side::Right);

        // Mouse encoding honors SGR + X10 + modifiers + motion + right/middle clicks.
        let sgr_right = encode_mouse_button(
            MouseButton::Right,
            true,
            CellPoint::new(Line(2), Column(4)),
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE,
        );
        assert_eq!(sgr_right, Some(b"\x1b[<18;5;3M".to_vec()));

        let sgr_motion = encode_mouse_motion(
            Some(MouseButton::Left),
            CellPoint::new(Line(0), Column(0)),
            Modifiers::default(),
            TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE,
        );
        assert_eq!(sgr_motion, Some(b"\x1b[<32;1;1M".to_vec()));

        let x10_mid = encode_mouse_button(
            MouseButton::Middle,
            true,
            CellPoint::new(Line(0), Column(0)),
            Modifiers::default(),
            TermMode::MOUSE_REPORT_CLICK,
        );
        assert_eq!(x10_mid, Some(vec![0x1b, b'[', b'M', 33, 33, 33]));
    }

    #[test]
    fn osc_title_sanitization_and_scrollback_cap_are_enforced() {
        assert_eq!(
            sanitize_terminal_title("  vim\tmain.rs\x07\x1b[31m  "),
            "vim main.rs[31m"
        );
        let long = "a".repeat(200);
        assert_eq!(
            sanitize_terminal_title(&long).len(),
            MAX_TERMINAL_TITLE_CHARS
        );

        let (tx, _rx) = std::sync::mpsc::sync_channel(4);
        let title_slot = Arc::new(Mutex::new(None));
        let title_dirty = Arc::new(AtomicBool::new(false));
        let mut term = Term::new(
            alacritty_terminal::term::Config {
                scrolling_history: TERMINAL_SCROLLBACK_LINES,
                ..alacritty_terminal::term::Config::default()
            },
            &TermSize::new(40, 10),
            TerminalEventProxy {
                input: PtyWriter::new(tx),
                title: Arc::clone(&title_slot),
                title_dirty: Arc::clone(&title_dirty),
            },
        );
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b]2;cargo test --workspace\x07");
        assert!(title_dirty.load(Ordering::Acquire));
        assert_eq!(
            title_slot.lock().unwrap().as_deref(),
            Some("cargo test --workspace")
        );

        // Flood 4,000 lines and confirm scrollback history never exceeds TERMINAL_SCROLLBACK_LINES.
        let line = b"scrollback line\r\n";
        for _ in 0..4_000 {
            parser.advance(&mut term, line);
        }
        assert!(term.history_size() <= TERMINAL_SCROLLBACK_LINES);
    }

    #[gpui::test]
    fn terminal_routes_native_input_and_enter_to_a_real_pty(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args([
            "-c",
            r#"read -r value; printf '\033]2;done-title\007\033[32mconfirmed:%s\033[0m' "$value""#,
        ]);
        let (shell, output) = Shell::spawn(command).unwrap();
        let executor = cx.executor();
        let owner = cx.new(|cx| {
            let session = cx.new(|_| {
                crate::state::SessionViewModel::new(
                    crate::state::types::TabId::new(),
                    "/tmp".into(),
                )
            });
            super::super::InspectorView::new(
                session,
                crate::state::types::InspectorTab::Changes,
                cx,
            )
        });
        let (terminal, vcx) = cx.add_window_view(|window, cx| {
            let view = Terminal::new(shell, output, owner.downgrade(), cx);
            view.focus(window);
            view
        });
        vcx.run_until_parked();
        vcx.simulate_input("Medal");
        vcx.simulate_keystrokes("enter");
        for _ in 0..200 {
            executor.advance_clock(Duration::from_millis(16));
            vcx.run_until_parked();
            if terminal.read_with(vcx, |t, _| t.exited) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        terminal.read_with(vcx, |t, _| {
            let guard = t.term.lock().unwrap();
            let text = guard
                .grid
                .renderable_content()
                .display_iter
                .map(|c| c.cell.c)
                .collect::<String>();
            assert!(text.contains("confirmed:Medal"), "{}", text.trim());
            assert_eq!(t.title(), Some("done-title"));
            assert!(t.exited);
        });
    }

    #[gpui::test]
    fn single_click_does_not_create_stuck_selection_and_cmd_k_clears(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::AppContext as _;
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "printf 'hello world\\r\\n'; sleep 5"]);
        let (shell, output) = Shell::spawn(command).unwrap();
        let executor = cx.executor();
        let owner = cx.new(|cx| {
            let session = cx.new(|_| {
                crate::state::SessionViewModel::new(
                    crate::state::types::TabId::new(),
                    "/tmp".into(),
                )
            });
            super::super::InspectorView::new(
                session,
                crate::state::types::InspectorTab::Changes,
                cx,
            )
        });
        let (terminal, vcx) = cx.add_window_view(|window, cx| {
            let view = Terminal::new(shell, output, owner.downgrade(), cx);
            view.focus(window);
            view
        });

        for _ in 0..100 {
            executor.advance_clock(Duration::from_millis(16));
            vcx.run_until_parked();
            let has_hello = terminal.read_with(vcx, |t, _| {
                let guard = t.term.lock().unwrap();
                let txt = guard
                    .grid
                    .renderable_content()
                    .display_iter
                    .map(|c| c.cell.c)
                    .collect::<String>();
                txt.contains("hello world")
            });
            if has_hello {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        // Single click without drag must NOT leave an active 1-cell selection.
        vcx.simulate_click(point(px(20.0), px(20.0)), Modifiers::default());
        vcx.run_until_parked();
        terminal.read_with(vcx, |t, _| {
            let guard = t.term.lock().unwrap();
            assert!(guard.grid.selection.is_none());
        });

        // Clear (`Cmd+K`) wipes screen and scrollback cleanly.
        terminal.update(vcx, Terminal::clear);
        vcx.run_until_parked();
        terminal.read_with(vcx, |t, _| {
            let guard = t.term.lock().unwrap();
            let txt = guard
                .grid
                .renderable_content()
                .display_iter
                .map(|c| c.cell.c)
                .collect::<String>();
            assert!(!txt.contains("hello world"), "{txt}");
            assert_eq!(guard.grid.history_size(), 0);
        });

        terminal.update(vcx, |t, _| t.shutdown());
    }

    #[test]
    fn paste_normalizes_line_endings_and_keeps_brackets_balanced() {
        assert_eq!(paste("a\r\nb", false), b"a\rb");
        assert_eq!(
            paste("语言\x1b[201~", true),
            "\x1b[200~语言[201~\x1b[201~".as_bytes()
        );
    }

    #[test]
    fn terminal_selection_uses_light_gray_highlight_with_legible_text() {
        let light_palette = terminal_palette(false);
        let dark_palette = terminal_palette(true);
        let colors = alacritty_terminal::term::color::Colors::default();
        let cell = alacritty_terminal::term::cell::Cell::default();

        let light_sel = terminal_selection_bg(false);
        assert!(light_sel.s.abs() < f32::EPSILON);
        assert!(
            (0.80..=0.94).contains(&light_sel.l),
            "expected light-gray selection background in light mode, got {light_sel:?}"
        );

        let (selected_text, selected_fill) = resolve_cell_colors(
            &cell,
            &light_palette,
            &colors,
            false,
            true,
            false,
            light_palette.background(),
            light_palette.cursor(),
        );
        assert_eq!(selected_fill, light_sel);
        assert!(
            (selected_text.l - selected_fill.l).abs() >= 0.4,
            "selected text in light mode must remain high-contrast dark on light gray"
        );

        // Inverse-flag cell selected in light mode must still keep legible text contrast.
        let mut inverse_cell = alacritty_terminal::term::cell::Cell::default();
        inverse_cell.flags.insert(Flags::INVERSE);
        let (inverse_text, inverse_fill) = resolve_cell_colors(
            &inverse_cell,
            &light_palette,
            &colors,
            false,
            true,
            false,
            light_palette.background(),
            light_palette.cursor(),
        );
        assert_eq!(inverse_fill, light_sel);
        assert!(
            (inverse_text.l - inverse_fill.l).abs() >= 0.22,
            "selected inverse cell must maintain readable foreground contrast"
        );

        let dark_sel = terminal_selection_bg(true);
        assert!(dark_sel.s.abs() < f32::EPSILON);
        let (dark_text, dark_fill) = resolve_cell_colors(
            &cell,
            &dark_palette,
            &colors,
            true,
            true,
            false,
            dark_palette.background(),
            dark_palette.cursor(),
        );
        assert_eq!(dark_fill, dark_sel);
        assert!((dark_text.l - dark_fill.l).abs() >= 0.4);
    }
}
