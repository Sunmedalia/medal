//! GPUI terminal surface. Alacritty owns the grid, selection and scrollback.
use crate::{
    runtime::pty::{Shell, ShellInput},
    theme::MedalTheme,
    ui::primitives::utf16,
};
use alacritty_terminal::{
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::{Point as CellPoint, Side},
    selection::{Selection, SelectionType},
    term::{Term, TermMode, cell::Flags, test::TermSize},
    vte::ansi::{CursorShape, Processor},
};
use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, FocusHandle,
    FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement as _, Pixels, Point, Render, Styled as _, TextRun, UTF16Selection, Window,
    canvas, div, fill, font, point, px, size,
};
use gpui_terminal::{ColorPalette, input::keystroke_to_bytes, mouse};
use std::ops::Range;

const HEIGHT: Pixels = px(19.);
const FONT: Pixels = px(13.);

struct Replies(ShellInput);
impl EventListener for Replies {
    fn send_event(&self, event: Event) {
        // Never give terminal escape sequences access to the system clipboard.
        if let Event::PtyWrite(data) = event {
            let _ = self.0.send(data.into_bytes());
        }
    }
}

pub(super) struct Terminal {
    shell: Shell,
    grid: Term<Replies>,
    focus: FocusHandle,
    origin: Point<Pixels>,
    width: Pixels,
    palette: ColorPalette,
    dark: bool,
    preedit: String,
    scroll_delta: f32,
    pub(super) exited: bool,
    pump_task: Option<gpui::Task<()>>,
}

struct PendingRun {
    row_y: f32,
    start_col: usize,
    next_col: usize,
    fg: gpui::Hsla,
    bold: bool,
    italic: bool,
    text: String,
}
impl Terminal {
    pub(super) fn new(
        shell: Shell,
        output: async_channel::Receiver<Vec<u8>>,
        owner: gpui::WeakEntity<super::InspectorView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let grid = Term::new(
            alacritty_terminal::term::Config::default(),
            &TermSize::new(80, 24),
            Replies(shell.input.clone()),
        );
        let pump_task = cx.spawn(async move |weak, cx| {
            let mut parser: Processor = Processor::new();
            while let Ok(bytes) = output.recv().await {
                if weak
                    .update(cx, |view, cx| {
                        parser.advance(&mut view.grid, &bytes);
                        for _ in 0..8 {
                            let Ok(more) = output.try_recv() else {
                                break;
                            };
                            parser.advance(&mut view.grid, &more);
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(8))
                    .await;
            }
            let _ = weak.update(cx, |view, cx| {
                view.shell.reap();
                view.exited = true;
                cx.notify();
            });
            let _ = owner.update(cx, |_, cx| cx.notify());
        });
        Self {
            shell,
            grid,
            focus: cx.focus_handle(),
            origin: Point::default(),
            width: px(8.),
            palette: terminal_palette(false),
            dark: false,
            preedit: String::new(),
            scroll_delta: 0.,
            exited: false,
            pump_task: Some(pump_task),
        }
    }

    pub(super) fn shutdown(&mut self) {
        self.pump_task = None;
        self.shell.reap();
        self.exited = true;
    }
    pub(super) fn is_composing(&self) -> bool {
        !self.preedit.is_empty()
    }

    pub(super) fn focus(&self, window: &mut Window) {
        window.focus(&self.focus);
    }

    fn send(&mut self, data: Vec<u8>, cx: &mut Context<Self>) {
        self.grid.scroll_display(Scroll::Bottom);
        self.grid.selection = None;
        let _ = self.shell.input.send(data);
        cx.notify();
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
                    if let Some(text) = self.grid.selection_to_string() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.send(
                            paste(&text, self.grid.mode().contains(TermMode::BRACKETED_PASTE)),
                            cx,
                        );
                    }
                }
                _ => return,
            }
        } else {
            // Support macOS Option+Backspace / Option+Left / Option+Right word editing.
            if mods.alt && !mods.control {
                match k.key.as_str() {
                    "backspace" => {
                        self.send(b"\x1b\x7f".to_vec(), cx);
                        cx.stop_propagation();
                        return;
                    }
                    "left" => {
                        self.send(b"\x1bb".to_vec(), cx);
                        cx.stop_propagation();
                        return;
                    }
                    "right" => {
                        self.send(b"\x1bf".to_vec(), cx);
                        cx.stop_propagation();
                        return;
                    }
                    _ => {}
                }
            }
            // Printable text (including Option-composed symbols like `|`, `\`, `[`, `]`, `{`,
            // `}`, `~`, `@` on non-US macOS layouts and IME input) goes through GPUI's native
            // `NSTextInputClient` path.
            if !mods.control
                && k.key_char.is_some()
                && (k.key.chars().count() == 1 || k.key == "space")
            {
                return;
            }
            if let Some(data) = keystroke_to_bytes(k, *self.grid.mode()) {
                self.send(data, cx);
            }
        }
        cx.stop_propagation();
    }

    fn cell(&self, pos: Point<Pixels>) -> CellPoint {
        let mut p = mouse::pixel_to_cell(pos, self.origin, self.width, HEIGHT);
        p.column = p.column.min(self.grid.last_column());
        p.line = p.line.min(self.grid.bottommost_line());
        p
    }

    fn selection_point(&self, pos: Point<Pixels>) -> CellPoint {
        let mut p = self.cell(pos);
        p.line.0 -= i32::try_from(self.grid.grid().display_offset()).unwrap_or(0);
        p
    }

    fn down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window);
        if !e.modifiers.shift
            && let Some(data) = mouse::mouse_button_report(
                e.button,
                true,
                self.cell(e.position),
                0,
                *self.grid.mode(),
            )
        {
            self.send(data, cx);
        } else {
            let kind = match e.click_count {
                1 => SelectionType::Simple,
                2 => SelectionType::Semantic,
                _ => SelectionType::Lines,
            };
            self.grid.selection = Some(Selection::new(
                kind,
                self.selection_point(e.position),
                Side::Left,
            ));
            cx.notify();
        }
    }
    #[allow(
        clippy::too_many_lines,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        self.origin = bounds.origin;
        let base = font(MedalTheme::mono_font());
        let run = TextRun {
            len: 1,
            font: base.clone(),
            color: self.palette.foreground(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        self.width = window
            .text_system()
            .shape_line("M".into(), FONT, &[run], None)
            .width
            .max(px(1.));
        if bounds.size.width >= px(20.) && bounds.size.height >= px(20.) {
            let cols = ((bounds.size.width / self.width) as u16).max(2);
            let rows = ((bounds.size.height / HEIGHT) as u16).max(1);
            if self.grid.columns() != usize::from(cols)
                || self.grid.screen_lines() != usize::from(rows)
            {
                self.grid.resize(TermSize::new(cols.into(), rows.into()));
                self.shell.resize(rows, cols);
            }
        }
        let focused = self.focus.is_focused(window);
        let content = self.grid.renderable_content();
        let default_bg = self.palette.background();

        // Batch adjacent cells on the same visual row with identical font style & foreground
        // color so CoreText shapes per-run instead of per-cell.
        let flush_run = |pending: &mut Option<PendingRun>,
                         origin_base: Point<Pixels>,
                         cell_w: Pixels,
                         base_font: &gpui::Font,
                         window: &mut Window,
                         cx: &mut App| {
            let Some(run_buf) = pending.take() else {
                return;
            };
            if run_buf.text.is_empty() {
                return;
            }
            let mut face = base_font.clone();
            if run_buf.bold {
                face.weight = FontWeight::BOLD;
            }
            if run_buf.italic {
                face.style = gpui::FontStyle::Italic;
            }
            let tr = TextRun {
                len: run_buf.text.len(),
                font: face,
                color: run_buf.fg,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let pos =
                origin_base + point(cell_w * run_buf.start_col as f32, HEIGHT * run_buf.row_y);
            let line = window
                .text_system()
                .shape_line(run_buf.text.into(), FONT, &[tr], None);
            let _ = line.paint(pos, HEIGHT, window, cx);
        };

        let mut pending_run: Option<PendingRun> = None;
        for indexed in content.display_iter {
            let p = indexed.point;
            let cell = indexed.cell;
            let row_y = p.line.0 as f32 + content.display_offset as f32;
            let origin = self.origin + point(self.width * p.column.0 as f32, HEIGHT * row_y);
            let mut fg = self.palette.resolve(cell.fg, content.colors);
            let mut bg = self.palette.resolve(cell.bg, content.colors);
            let cursor =
                content.cursor.point == p && content.cursor.shape != CursorShape::Hidden && focused;
            let selected = content.selection.is_some_and(|s| s.contains(p));
            if cell.flags.contains(Flags::INVERSE) ^ (cursor || selected) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if bg != default_bg {
                window.paint_quad(fill(Bounds::new(origin, size(self.width, HEIGHT)), bg));
            }
            if cell.flags.contains(Flags::UNDERLINE) {
                window.paint_quad(fill(
                    Bounds::new(
                        origin + point(px(0.), HEIGHT - px(2.)),
                        size(self.width, px(1.)),
                    ),
                    fg,
                ));
            }
            if cell.c == ' '
                || cell
                    .flags
                    .intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER)
            {
                flush_run(&mut pending_run, self.origin, self.width, &base, window, cx);
                continue;
            }
            let bold = cell.flags.contains(Flags::BOLD);
            let italic = cell.flags.contains(Flags::ITALIC);
            let is_wide = cell.flags.contains(Flags::WIDE_CHAR);
            // Restrict horizontal run batching to pure printable ASCII cells without zero-width
            // combining marks so fallback/symbol glyphs always anchor at exact column coordinates.
            let is_batchable = cell.c.is_ascii_graphic() && !is_wide && cell.zerowidth().is_none();
            let can_append = pending_run.as_ref().is_some_and(|r| {
                is_batchable
                    && (r.row_y - row_y).abs() < f32::EPSILON
                    && r.next_col == p.column.0
                    && r.fg == fg
                    && r.bold == bold
                    && r.italic == italic
            });
            if !can_append {
                flush_run(&mut pending_run, self.origin, self.width, &base, window, cx);
                pending_run = Some(PendingRun {
                    row_y,
                    start_col: p.column.0,
                    next_col: p.column.0,
                    fg,
                    bold,
                    italic,
                    text: String::new(),
                });
            }
            if let Some(r) = &mut pending_run {
                r.text.push(cell.c);
                if let Some(extra) = cell.zerowidth() {
                    r.text.extend(extra);
                }
                r.next_col = p.column.0 + if is_wide { 2 } else { 1 };
                if !is_batchable {
                    flush_run(&mut pending_run, self.origin, self.width, &base, window, cx);
                }
            }
        }
        flush_run(&mut pending_run, self.origin, self.width, &base, window, cx);

        // Paint active IME preedit on top of the cursor with an opaque background so CJK
        // composition never collides with underlying terminal cells, clamped to visible rows.
        if focused && !self.preedit.is_empty() {
            let p = content.cursor.point;
            let max_row = self.grid.screen_lines().saturating_sub(1) as f32;
            let preedit_row = (p.line.0 as f32 + content.display_offset as f32).clamp(0.0, max_row);
            let preedit_origin =
                self.origin + point(self.width * p.column.0 as f32, HEIGHT * preedit_row);
            let run = TextRun {
                len: self.preedit.len(),
                font: base,
                color: self.palette.foreground(),
                background_color: None,
                underline: Some(gpui::UnderlineStyle {
                    thickness: px(1.),
                    color: Some(self.palette.foreground()),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let line =
                window
                    .text_system()
                    .shape_line(self.preedit.clone().into(), FONT, &[run], None);
            window.paint_quad(fill(
                Bounds::new(preedit_origin, size(line.width.max(self.width), HEIGHT)),
                default_bg,
            ));
            let _ = line.paint(preedit_origin, HEIGHT, window, cx);
        }
    }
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
        }
        let entity = cx.entity();
        let focus = self.focus.clone();
        div()
            .size_full()
            .overflow_hidden()
            .bg(self.palette.background())
            .p(px(6.))
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::down))
            .on_mouse_move(cx.listener(|this, e: &gpui::MouseMoveEvent, _, cx| {
                if e.dragging() {
                    let p = this.selection_point(e.position);
                    if let Some(sel) = &mut this.grid.selection {
                        sel.update(p, Side::Right);
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, e: &gpui::MouseUpEvent, _, cx| {
                    if !e.modifiers.shift
                        && let Some(data) = mouse::mouse_button_report(
                            e.button,
                            false,
                            this.cell(e.position),
                            0,
                            *this.grid.mode(),
                        )
                    {
                        this.send(data, cx);
                    }
                }),
            )
            .on_scroll_wheel(cx.listener(|this, e: &gpui::ScrollWheelEvent, _, cx| {
                cx.stop_propagation();
                this.scroll_delta += e.delta.pixel_delta(HEIGHT).y / HEIGHT;
                #[allow(clippy::cast_possible_truncation)]
                let lines = this.scroll_delta.clamp(-60., 60.) as i32;
                this.scroll_delta = this.scroll_delta.fract();
                if lines == 0 {
                    return;
                }
                if let Some(data) =
                    mouse::scroll_report(lines, this.cell(e.position), 0, *this.grid.mode())
                {
                    this.send(data, cx);
                } else {
                    this.grid.scroll_display(Scroll::Delta(lines));
                    cx.notify();
                }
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
                    .text_color(self.palette.foreground())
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
        self.send(text.as_bytes().to_vec(), cx);
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !text.is_empty() && self.grid.grid().display_offset() > 0 {
            self.grid.scroll_display(Scroll::Bottom);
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
        let p = self.grid.grid().cursor.point;
        let offset = self.grid.grid().display_offset() as f32;
        let max_row = self.grid.screen_lines().saturating_sub(1) as f32;
        let row_y = (p.line.0 as f32 + offset).clamp(0.0, max_row);
        Some(Bounds::new(
            self.origin + point(self.width * p.column.0 as f32, HEIGHT * row_y),
            size(self.width, HEIGHT),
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
    #[gpui::test]
    fn terminal_routes_native_input_and_enter_to_a_real_pty(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        use std::time::Duration;
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args([
            "-c",
            r#"read -r value; printf '\033[32mconfirmed:%s\033[0m' "$value""#,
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
            executor.advance_clock(Duration::from_millis(10));
            vcx.run_until_parked();
            if terminal.read_with(vcx, |t, _| t.exited) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        terminal.read_with(vcx, |t, _| {
            let text = t
                .grid
                .renderable_content()
                .display_iter
                .map(|c| c.cell.c)
                .collect::<String>();
            assert!(text.contains("confirmed:Medal"), "{}", text.trim());
            assert!(t.exited);
        });
    }

    #[test]
    fn paste_normalizes_line_endings_and_keeps_brackets_balanced() {
        assert_eq!(paste("a\r\nb", false), b"a\rb");
        assert_eq!(
            paste("语言\x1b[201~", true),
            "\x1b[200~语言[201~\x1b[201~".as_bytes()
        );
    }
}
