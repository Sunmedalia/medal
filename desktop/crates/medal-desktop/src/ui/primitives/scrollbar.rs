//! Interactive bare-GPUI overlay scrollbars for [`gpui::ScrollHandle`]-backed viewports.
//!
//! Supports both vertical and horizontal tracks with dynamic thumb sizing, hover emphasis,
//! click-on-track jumping, and smooth window-wide pointer dragging (even when the cursor leaves
//! the narrow track while dragging).

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, Bounds, DispatchPhase, ElementId, Hitbox, HitboxBehavior, Hsla,
    InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, ScrollHandle, Styled as _, Window, canvas, div, fill,
    point, px, size,
};

use crate::theme::MedalTheme;

/// Width (vertical) or height (horizontal) in logical pixels reserved for a scrollbar track.
pub const SCROLLBAR_TRACK_THICKNESS: f32 = 11.0;

/// Rest thickness in logical pixels of the rounded scrollbar thumb pill.
const SCROLLBAR_THUMB_THICKNESS_REST: f32 = 6.0;

/// Emphasized thickness in logical pixels of the thumb pill while hovered or dragged.
const SCROLLBAR_THUMB_THICKNESS_ACTIVE: f32 = 7.5;

/// End inset in logical pixels separating the thumb from the track edges.
const SCROLLBAR_TRACK_PADDING: f32 = 2.0;

/// Minimum thumb length in logical pixels so very long documents remain easy to grab.
const SCROLLBAR_MIN_THUMB_LEN: f32 = 28.0;

/// Minimum overflow in logical pixels required before a scrollbar becomes visible/interactive.
const SCROLLBAR_MIN_OVERFLOW: f32 = 0.5;

/// Orientation of a [`render_scrollbar`] track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScrollbarAxis {
    /// Vertical scrollbar along the right edge of a viewport.
    Vertical,
    /// Horizontal scrollbar along the bottom edge of a viewport.
    Horizontal,
}

/// Pure geometric layout of a scrollbar thumb inside its track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThumbMetrics {
    /// Start offset of the thumb from the track's leading edge (in logical pixels).
    pub thumb_offset: f32,
    /// Length of the thumb along the track axis (in logical pixels).
    pub thumb_len: f32,
    /// Draggable travel distance (`inner_track_len - thumb_len`) in logical pixels.
    pub travel: f32,
}

/// Active pointer-drag anchor for a scrollbar thumb.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollbarDrag {
    /// Axis currently being dragged.
    pub axis: ScrollbarAxis,
    /// Window-space pointer coordinate along `axis` when dragging began.
    pub start_pointer: f32,
    /// Positive scroll position (`0.0 ..= max_scroll`) when dragging began.
    pub start_scroll: f32,
    /// Maximum scrollable distance (`> 0.0`) along `axis` when dragging began.
    pub max_scroll: f32,
    /// Draggable thumb travel distance along `axis` when dragging began.
    pub travel: f32,
}

/// Shared hover and drag interaction state for a pair of vertical/horizontal scrollbars bound
/// to one scrollable viewport.
#[derive(Clone, Debug, Default)]
pub struct ScrollbarState {
    drag: Rc<Cell<Option<ScrollbarDrag>>>,
    hovered_vertical: Rc<Cell<bool>>,
    hovered_horizontal: Rc<Cell<bool>>,
}

impl ScrollbarState {
    /// Create a fresh idle [`ScrollbarState`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear any active drag or hover flags (for example when switching viewed diffs).
    pub fn reset(&self) {
        self.drag.set(None);
        self.hovered_vertical.set(false);
        self.hovered_horizontal.set(false);
    }

    /// Return the currently active thumb drag, if any.
    pub fn active_drag(&self) -> Option<ScrollbarDrag> {
        self.drag.get()
    }

    fn set_drag(&self, drag: Option<ScrollbarDrag>) {
        self.drag.set(drag);
    }

    fn is_hovered(&self, axis: ScrollbarAxis) -> bool {
        match axis {
            ScrollbarAxis::Vertical => self.hovered_vertical.get(),
            ScrollbarAxis::Horizontal => self.hovered_horizontal.get(),
        }
    }

    fn set_hovered(&self, axis: ScrollbarAxis, hovered: bool) {
        match axis {
            ScrollbarAxis::Vertical => self.hovered_vertical.set(hovered),
            ScrollbarAxis::Horizontal => self.hovered_horizontal.set(hovered),
        }
    }
}

/// Compute thumb position and size inside a scrollbar track, returning `None` when the viewport
/// has no meaningful overflow along this axis.
pub fn compute_thumb_metrics(
    track_len: f32,
    viewport_len: f32,
    max_scroll: f32,
    scroll_pos: f32,
) -> Option<ThumbMetrics> {
    if !track_len.is_finite()
        || !viewport_len.is_finite()
        || !max_scroll.is_finite()
        || max_scroll <= SCROLLBAR_MIN_OVERFLOW
        || track_len <= SCROLLBAR_TRACK_PADDING * 2.0 + 1.0
        || viewport_len <= 0.0
    {
        return None;
    }

    let inner_len = (track_len - SCROLLBAR_TRACK_PADDING * 2.0).max(1.0);
    let total_content = (viewport_len + max_scroll).max(1.0);
    let ratio = (viewport_len / total_content).clamp(0.0, 1.0);
    let thumb_len = (inner_len * ratio)
        .max(SCROLLBAR_MIN_THUMB_LEN)
        .min(inner_len);
    let travel = (inner_len - thumb_len).max(0.0);
    let progress = if scroll_pos.is_finite() {
        (scroll_pos / max_scroll).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let thumb_offset = SCROLLBAR_TRACK_PADDING + travel * progress;

    Some(ThumbMetrics {
        thumb_offset,
        thumb_len,
        travel,
    })
}

/// Compute the clamped positive scroll position for an ongoing thumb drag at `pointer_pos`.
pub fn scroll_pos_for_drag(drag: &ScrollbarDrag, pointer_pos: f32) -> f32 {
    if !pointer_pos.is_finite() || !drag.max_scroll.is_finite() || drag.max_scroll <= 0.0 {
        return 0.0;
    }
    if !drag.travel.is_finite() || drag.travel <= f32::EPSILON {
        return drag.start_scroll.clamp(0.0, drag.max_scroll);
    }
    let delta_px = pointer_pos - drag.start_pointer;
    let delta_scroll = (delta_px / drag.travel) * drag.max_scroll;
    (drag.start_scroll + delta_scroll).clamp(0.0, drag.max_scroll)
}

/// Compute the clamped positive scroll position when clicking the track outside the thumb so the
/// thumb centers on `local_pos`.
pub fn scroll_pos_for_track_click(local_pos: f32, metrics: ThumbMetrics, max_scroll: f32) -> f32 {
    if !local_pos.is_finite() || !max_scroll.is_finite() || max_scroll <= 0.0 {
        return 0.0;
    }
    if metrics.travel <= f32::EPSILON {
        return 0.0;
    }
    let target_thumb_start = local_pos - metrics.thumb_len * 0.5;
    let progress =
        ((target_thumb_start - SCROLLBAR_TRACK_PADDING) / metrics.travel).clamp(0.0, 1.0);
    progress * max_scroll
}

fn axis_scroll_metrics(scroll_handle: &ScrollHandle, axis: ScrollbarAxis) -> (f32, f32, f32, bool) {
    let max_offset = scroll_handle.max_offset();
    let offset = scroll_handle.offset();
    let viewport = scroll_handle.bounds().size;
    match axis {
        ScrollbarAxis::Vertical => {
            let max_scroll = f32::from(max_offset.height);
            let viewport_len = f32::from(viewport.height);
            let scroll_pos = (-f32::from(offset.y)).clamp(0.0, max_scroll.max(0.0));
            let has_cross_overflow = f32::from(max_offset.width) > SCROLLBAR_MIN_OVERFLOW;
            (viewport_len, max_scroll, scroll_pos, has_cross_overflow)
        }
        ScrollbarAxis::Horizontal => {
            let max_scroll = f32::from(max_offset.width);
            let viewport_len = f32::from(viewport.width);
            let scroll_pos = (-f32::from(offset.x)).clamp(0.0, max_scroll.max(0.0));
            let has_cross_overflow = f32::from(max_offset.height) > SCROLLBAR_MIN_OVERFLOW;
            (viewport_len, max_scroll, scroll_pos, has_cross_overflow)
        }
    }
}

fn effective_track_bounds(
    bounds: Bounds<Pixels>,
    axis: ScrollbarAxis,
    has_cross_overflow: bool,
) -> Bounds<Pixels> {
    if !has_cross_overflow {
        return bounds;
    }
    let corner = px(SCROLLBAR_TRACK_THICKNESS);
    match axis {
        ScrollbarAxis::Vertical => Bounds::new(
            bounds.origin,
            size(
                bounds.size.width,
                (bounds.size.height - corner).max(px(0.0)),
            ),
        ),
        ScrollbarAxis::Horizontal => Bounds::new(
            bounds.origin,
            size(
                (bounds.size.width - corner).max(px(0.0)),
                bounds.size.height,
            ),
        ),
    }
}

fn set_axis_scroll_pos(scroll_handle: &ScrollHandle, axis: ScrollbarAxis, pos: f32) {
    let mut offset = scroll_handle.offset();
    match axis {
        ScrollbarAxis::Vertical => offset.y = px(-pos),
        ScrollbarAxis::Horizontal => offset.x = px(-pos),
    }
    scroll_handle.set_offset(offset);
}

#[derive(Clone, Copy)]
struct ScrollbarPalette {
    track_rest: Hsla,
    track_hover: Hsla,
    track_drag: Hsla,
    thumb_rest: Hsla,
    thumb_hover: Hsla,
    thumb_drag: Hsla,
}

impl ScrollbarPalette {
    fn from_theme(theme: &MedalTheme) -> Self {
        Self {
            track_rest: theme.border_subtle.opacity(0.22),
            track_hover: theme.border.opacity(0.28),
            track_drag: theme.border.opacity(0.38),
            thumb_rest: theme.text_muted.opacity(0.48),
            thumb_hover: theme.text_secondary.opacity(0.72),
            thumb_drag: theme.text_secondary.opacity(0.90),
        }
    }
}

fn paint_scrollbar_visuals(
    active_bounds: Bounds<Pixels>,
    axis: ScrollbarAxis,
    metrics: ThumbMetrics,
    state: &ScrollbarState,
    palette: ScrollbarPalette,
    window: &mut Window,
) {
    let is_dragging = state.active_drag().is_some_and(|drag| drag.axis == axis);
    let is_hovered = state.is_hovered(axis);

    let (track_color, thumb_color, thumb_thickness) = if is_dragging {
        (
            palette.track_drag,
            palette.thumb_drag,
            SCROLLBAR_THUMB_THICKNESS_ACTIVE,
        )
    } else if is_hovered {
        (
            palette.track_hover,
            palette.thumb_hover,
            SCROLLBAR_THUMB_THICKNESS_ACTIVE,
        )
    } else {
        (
            palette.track_rest,
            palette.thumb_rest,
            SCROLLBAR_THUMB_THICKNESS_REST,
        )
    };

    window.paint_quad(fill(active_bounds, track_color));

    let thumb_bounds = match axis {
        ScrollbarAxis::Vertical => {
            let x_inset = ((f32::from(active_bounds.size.width) - thumb_thickness) * 0.5).max(0.0);
            Bounds::new(
                active_bounds.origin + point(px(x_inset), px(metrics.thumb_offset)),
                size(px(thumb_thickness), px(metrics.thumb_len)),
            )
        }
        ScrollbarAxis::Horizontal => {
            let y_inset = ((f32::from(active_bounds.size.height) - thumb_thickness) * 0.5).max(0.0);
            Bounds::new(
                active_bounds.origin + point(px(metrics.thumb_offset), px(y_inset)),
                size(px(metrics.thumb_len), px(thumb_thickness)),
            )
        }
    };
    window.paint_quad(fill(thumb_bounds, thumb_color).corner_radii(px(thumb_thickness * 0.5)));
}

fn register_scrollbar_mouse_handlers(
    active_bounds: Bounds<Pixels>,
    hitbox: Hitbox,
    axis: ScrollbarAxis,
    scroll_handle: &ScrollHandle,
    state: &ScrollbarState,
    window: &mut Window,
) {
    let current_view = window.current_view();

    // Mouse down on thumb starts dragging; mouse down on track jumps then drags.
    {
        let hitbox = hitbox.clone();
        let scroll_handle = scroll_handle.clone();
        let state = state.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble
                || event.button != MouseButton::Left
                || !hitbox.is_hovered(window)
            {
                return;
            }
            let (vp_len, max_s, cur_s, _) = axis_scroll_metrics(&scroll_handle, axis);
            let t_len = match axis {
                ScrollbarAxis::Vertical => f32::from(active_bounds.size.height),
                ScrollbarAxis::Horizontal => f32::from(active_bounds.size.width),
            };
            let Some(m) = compute_thumb_metrics(t_len, vp_len, max_s, cur_s) else {
                return;
            };

            cx.stop_propagation();
            let (pointer, local_pos) = match axis {
                ScrollbarAxis::Vertical => (
                    f32::from(event.position.y),
                    f32::from(event.position.y - active_bounds.origin.y),
                ),
                ScrollbarAxis::Horizontal => (
                    f32::from(event.position.x),
                    f32::from(event.position.x - active_bounds.origin.x),
                ),
            };

            let on_thumb = local_pos >= m.thumb_offset && local_pos <= m.thumb_offset + m.thumb_len;
            let start_scroll = if on_thumb {
                cur_s
            } else {
                let jumped = scroll_pos_for_track_click(local_pos, m, max_s);
                set_axis_scroll_pos(&scroll_handle, axis, jumped);
                jumped
            };

            state.set_drag(Some(ScrollbarDrag {
                axis,
                start_pointer: pointer,
                start_scroll,
                max_scroll: max_s,
                travel: m.travel,
            }));
            cx.notify(current_view);
        });
    }

    // Mouse move updates hover emphasis or applies active thumb dragging anywhere in the window.
    {
        let scroll_handle = scroll_handle.clone();
        let state = state.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            if let Some(drag) = state.active_drag()
                && drag.axis == axis
            {
                if event.pressed_button != Some(MouseButton::Left) {
                    state.set_drag(None);
                    cx.notify(current_view);
                    return;
                }
                let pointer = match axis {
                    ScrollbarAxis::Vertical => f32::from(event.position.y),
                    ScrollbarAxis::Horizontal => f32::from(event.position.x),
                };
                let next_scroll = scroll_pos_for_drag(&drag, pointer);
                set_axis_scroll_pos(&scroll_handle, axis, next_scroll);
                cx.stop_propagation();
                cx.notify(current_view);
                return;
            }

            let hovered_now = hitbox.is_hovered(window);
            if hovered_now != state.is_hovered(axis) {
                state.set_hovered(axis, hovered_now);
                cx.notify(current_view);
            }
        });
    }

    // Mouse up finishes dragging.
    {
        let state = state.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            if state.active_drag().is_some_and(|drag| drag.axis == axis) {
                state.set_drag(None);
                cx.stop_propagation();
                cx.notify(current_view);
            }
        });
    }
}

/// Render an interactive overlay scrollbar track bound to `scroll_handle`.
///
/// Place this element as a sibling *after* the scrollable container inside a `.relative()`
/// wrapper so the container's `prepaint` has already populated `scroll_handle.max_offset()` and
/// `scroll_handle.bounds()` before the scrollbar paints.
pub fn render_scrollbar(
    id: impl Into<ElementId>,
    debug_name: &'static str,
    axis: ScrollbarAxis,
    scroll_handle: ScrollHandle,
    state: ScrollbarState,
    theme: &MedalTheme,
) -> AnyElement {
    let palette = ScrollbarPalette::from_theme(theme);
    let scroll_for_prepaint = scroll_handle.clone();
    let scroll_for_paint = scroll_handle;
    let state_for_paint = state;

    let scrollbar_canvas = canvas(
        move |bounds, window, _cx| {
            let (viewport_len, max_scroll, scroll_pos, has_cross) =
                axis_scroll_metrics(&scroll_for_prepaint, axis);
            let active_bounds = effective_track_bounds(bounds, axis, has_cross);
            let track_len = match axis {
                ScrollbarAxis::Vertical => f32::from(active_bounds.size.height),
                ScrollbarAxis::Horizontal => f32::from(active_bounds.size.width),
            };
            compute_thumb_metrics(track_len, viewport_len, max_scroll, scroll_pos).map(|_| {
                let hitbox = window.insert_hitbox(active_bounds, HitboxBehavior::Normal);
                (active_bounds, hitbox)
            })
        },
        move |_bounds, prepaint_state, window, _cx| {
            let Some((active_bounds, hitbox)) = prepaint_state else {
                if state_for_paint.is_hovered(axis) {
                    state_for_paint.set_hovered(axis, false);
                }
                if state_for_paint
                    .active_drag()
                    .is_some_and(|d| d.axis == axis)
                {
                    state_for_paint.set_drag(None);
                }
                return;
            };

            let (viewport_len, max_scroll, scroll_pos, _) =
                axis_scroll_metrics(&scroll_for_paint, axis);
            let track_len = match axis {
                ScrollbarAxis::Vertical => f32::from(active_bounds.size.height),
                ScrollbarAxis::Horizontal => f32::from(active_bounds.size.width),
            };
            let Some(metrics) =
                compute_thumb_metrics(track_len, viewport_len, max_scroll, scroll_pos)
            else {
                return;
            };

            paint_scrollbar_visuals(
                active_bounds,
                axis,
                metrics,
                &state_for_paint,
                palette,
                window,
            );
            register_scrollbar_mouse_handlers(
                active_bounds,
                hitbox,
                axis,
                &scroll_for_paint,
                &state_for_paint,
                window,
            );
        },
    )
    .size_full();

    let mut wrapper = div()
        .id(id)
        .debug_selector(move || debug_name.into())
        .absolute();

    wrapper = match axis {
        ScrollbarAxis::Vertical => wrapper
            .top_0()
            .right_0()
            .bottom_0()
            .w(px(SCROLLBAR_TRACK_THICKNESS)),
        ScrollbarAxis::Horizontal => wrapper
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(SCROLLBAR_TRACK_THICKNESS)),
    };

    wrapper.child(scrollbar_canvas).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_metrics_hides_when_content_fits_and_scales_when_overflowing() {
        assert_eq!(compute_thumb_metrics(200.0, 200.0, 0.0, 0.0), None);
        assert_eq!(compute_thumb_metrics(200.0, 200.0, 0.4, 0.0), None);
        assert_eq!(compute_thumb_metrics(2.0, 200.0, 100.0, 0.0), None);

        // Viewport 200, max_scroll 200 -> 50% ratio inside 196px inner track -> 98px thumb.
        let top = compute_thumb_metrics(200.0, 200.0, 200.0, 0.0).expect("overflow metrics");
        assert!((top.thumb_len - 98.0).abs() < 0.01);
        assert!((top.travel - 98.0).abs() < 0.01);
        assert!((top.thumb_offset - SCROLLBAR_TRACK_PADDING).abs() < 0.01);

        let mid = compute_thumb_metrics(200.0, 200.0, 200.0, 100.0).expect("mid metrics");
        assert!((mid.thumb_offset - (SCROLLBAR_TRACK_PADDING + 49.0)).abs() < 0.01);

        let bottom = compute_thumb_metrics(200.0, 200.0, 200.0, 200.0).expect("bottom metrics");
        assert!((bottom.thumb_offset - (SCROLLBAR_TRACK_PADDING + 98.0)).abs() < 0.01);

        // Extremely long content clamps thumb length to minimum grab size.
        let huge = compute_thumb_metrics(200.0, 200.0, 50_000.0, 0.0).expect("huge metrics");
        assert!((huge.thumb_len - SCROLLBAR_MIN_THUMB_LEN).abs() < 0.01);
    }

    #[test]
    fn drag_and_track_click_math_clamp_smoothly() {
        let drag = ScrollbarDrag {
            axis: ScrollbarAxis::Vertical,
            start_pointer: 100.0,
            start_scroll: 50.0,
            max_scroll: 400.0,
            travel: 100.0,
        };
        assert!((scroll_pos_for_drag(&drag, 125.0) - 150.0).abs() < 0.01);
        assert!((scroll_pos_for_drag(&drag, 300.0) - 400.0).abs() < 0.01);
        assert!((scroll_pos_for_drag(&drag, 0.0) - 0.0).abs() < 0.01);

        let metrics = compute_thumb_metrics(200.0, 200.0, 400.0, 0.0).expect("metrics");
        let start = scroll_pos_for_track_click(0.0, metrics, 400.0);
        let center = scroll_pos_for_track_click(100.0, metrics, 400.0);
        let end = scroll_pos_for_track_click(200.0, metrics, 400.0);
        assert!((start - 0.0).abs() < 0.01);
        assert!((center - 200.0).abs() < 1.0);
        assert!((end - 400.0).abs() < 0.01);
    }
}
