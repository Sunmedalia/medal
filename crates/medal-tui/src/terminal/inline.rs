//! 动态高度 Inline 视口终端管理器、双缓冲差量刷新与 Alt-Screen 全屏切换。

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect, Size};
use ratatui::text::Line;

use crate::error::TuiError;
use crate::wrap::wrap_line;

use super::TerminalSurface;

/// 具备动态高度、零闪烁同步输出与原生 Scrollback 写入能力的 Inline 视口终端管理器。
#[derive(Debug)]
pub struct InlineTerminal<S: TerminalSurface> {
    pub(super) surface: S,
    viewport_area: Rect,
    screen_size: Size,
    pub(super) last_cursor_offset_y: u16,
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
