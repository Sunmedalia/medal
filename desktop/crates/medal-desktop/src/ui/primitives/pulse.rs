//! Isolated GPUI pulse animation views preventing parent-view 60–120 FPS re-renders.
//!
//! In GPUI 0.2.2, [`gpui::AnimationElement`] calls `window.request_animation_frame()`, which
//! notifies `window.current_view()` on every display refresh. Hosting repeating pulse dots and
//! streaming carets inside tiny dedicated [`PulseDot`] and [`PulseCaret`] entities scopes those
//! frame notifications strictly to the `7×7` or `7×14` indicator instead of re-rendering an
//! entire virtualized chat transcript every frame.

use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, Context, Hsla, IntoElement, Pixels, Render, Styled as _, Window,
    div, pulsating_between, px,
};

/// Default pulse cycle duration in milliseconds for [`PulseDot`].
pub const DEFAULT_DOT_PULSE_MS: u64 = 1_100;
/// Default minimum opacity reached at the trough of a [`PulseDot`] pulse cycle.
pub const DEFAULT_DOT_MIN_OPACITY: f32 = 0.25;

/// Default pulse cycle duration in milliseconds for [`PulseCaret`].
pub const DEFAULT_CARET_PULSE_MS: u64 = 850;
/// Default minimum opacity reached at the trough of a [`PulseCaret`] pulse cycle.
pub const DEFAULT_CARET_MIN_OPACITY: f32 = 0.18;

/// Isolated circular indicator dot that pulses smoothly when `active == true` and renders as a
/// static zero-overhead circle when `active == false`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PulseDot {
    color: Hsla,
    size: Pixels,
    active: bool,
    duration_ms: u64,
    min_opacity: f32,
}

impl PulseDot {
    /// Create a [`PulseDot`] with `color`, circular diameter `size`, and initial pulse state.
    pub const fn new(color: Hsla, size: Pixels, active: bool) -> Self {
        Self {
            color,
            size,
            active,
            duration_ms: DEFAULT_DOT_PULSE_MS,
            min_opacity: DEFAULT_DOT_MIN_OPACITY,
        }
    }

    /// Override the repeating pulse duration in milliseconds (clamped to at least `100ms`).
    #[must_use]
    pub const fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = if duration_ms < 100 { 100 } else { duration_ms };
        self
    }

    /// Override the minimum opacity reached during each pulse trough (`0.0..=1.0`).
    #[must_use]
    pub const fn with_min_opacity(mut self, min_opacity: f32) -> Self {
        self.min_opacity = min_opacity.clamp(0.0, 1.0);
        self
    }

    /// Return the current dot tint color.
    pub const fn color(&self) -> Hsla {
        self.color
    }

    /// Return the circular diameter in logical pixels.
    pub const fn size(&self) -> Pixels {
        self.size
    }

    /// Return whether pulsing animation is currently active.
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Update the dot color, notifying GPUI only when it actually changed.
    pub fn set_color(&mut self, color: Hsla, cx: &mut Context<Self>) {
        if self.color != color {
            self.color = color;
            cx.notify();
        }
    }

    /// Update the dot diameter, notifying GPUI only when it actually changed.
    pub fn set_size(&mut self, size: Pixels, cx: &mut Context<Self>) {
        if self.size != size {
            self.size = size;
            cx.notify();
        }
    }

    /// Toggle whether the pulse animation is running, notifying GPUI only on state transitions.
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            cx.notify();
        }
    }

    /// Atomically sync both `color` and `active` state with zero notifications when unchanged.
    pub fn sync(&mut self, color: Hsla, active: bool, cx: &mut Context<Self>) {
        if self.color != color || self.active != active {
            self.color = color;
            self.active = active;
            cx.notify();
        }
    }
}

impl Render for PulseDot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let color = self.color;
        let base = div()
            .size(self.size)
            .flex_shrink_0()
            .rounded_full()
            .bg(color);

        if !self.active {
            return base.into_any_element();
        }

        base.with_animation(
            "isolated-pulse-dot",
            Animation::new(Duration::from_millis(self.duration_ms))
                .repeat()
                .with_easing(pulsating_between(self.min_opacity, 1.0)),
            move |el, delta| el.bg(color.opacity(delta)),
        )
        .into_any_element()
    }
}

/// Isolated streaming cursor caret (`7×14` rounded bar by default) whose repeating animation only
/// invalidates this view, leaving surrounding Markdown blocks untouched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PulseCaret {
    color: Hsla,
    width: Pixels,
    height: Pixels,
    active: bool,
    duration_ms: u64,
    min_opacity: f32,
}

impl PulseCaret {
    /// Create a [`PulseCaret`] with `color` and initial `active` pulsing state (`7×14px` default).
    pub const fn new(color: Hsla, active: bool) -> Self {
        Self {
            color,
            width: px(7.0),
            height: px(14.0),
            active,
            duration_ms: DEFAULT_CARET_PULSE_MS,
            min_opacity: DEFAULT_CARET_MIN_OPACITY,
        }
    }

    /// Customize the caret dimensions in logical pixels.
    #[must_use]
    pub const fn with_dimensions(mut self, width: Pixels, height: Pixels) -> Self {
        self.width = width;
        self.height = height;
        self
    }

    /// Override the repeating pulse duration in milliseconds (clamped to at least `100ms`).
    #[must_use]
    pub const fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = if duration_ms < 100 { 100 } else { duration_ms };
        self
    }

    /// Return the current caret tint color.
    pub const fn color(&self) -> Hsla {
        self.color
    }

    /// Return whether the caret pulse animation is active.
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Update the caret color, notifying GPUI only when it actually changed.
    pub fn set_color(&mut self, color: Hsla, cx: &mut Context<Self>) {
        if self.color != color {
            self.color = color;
            cx.notify();
        }
    }

    /// Toggle whether the caret pulse animation is running, notifying GPUI only on state changes.
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            cx.notify();
        }
    }

    /// Atomically sync both `color` and `active` state with zero notifications when unchanged.
    pub fn sync(&mut self, color: Hsla, active: bool, cx: &mut Context<Self>) {
        if self.color != color || self.active != active {
            self.color = color;
            self.active = active;
            cx.notify();
        }
    }
}

impl Render for PulseCaret {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let color = self.color;
        let base = div()
            .w(self.width)
            .h(self.height)
            .flex_shrink_0()
            .rounded(px(2.0))
            .bg(color);

        if !self.active {
            return base.into_any_element();
        }

        base.with_animation(
            "isolated-pulse-caret",
            Animation::new(Duration::from_millis(self.duration_ms))
                .repeat()
                .with_easing(pulsating_between(self.min_opacity, 1.0)),
            move |el, delta| el.bg(color.opacity(delta)),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use crate::theme::MedalTheme;

    use super::*;

    #[gpui::test]
    fn pulse_dot_and_caret_no_op_when_unchanged_and_render_both_states(cx: &mut TestAppContext) {
        let dark = MedalTheme::dark();
        let light = MedalTheme::light();

        let (dot, vcx) =
            cx.add_window_view(|_window, _cx| PulseDot::new(dark.accent, px(7.0), false));
        vcx.run_until_parked();

        let dot_notifications = Rc::new(Cell::new(0usize));
        let dot_counter = Rc::clone(&dot_notifications);
        let _dot_sub = vcx.update(|_window, cx| {
            cx.observe(&dot, move |_, _| {
                dot_counter.set(dot_counter.get() + 1);
            })
        });

        // No-op updates must not trigger any notifications.
        dot.update(vcx, |this, cx| {
            this.set_color(dark.accent, cx);
            this.set_size(px(7.0), cx);
            this.set_active(false, cx);
            this.sync(dark.accent, false, cx);
        });
        assert_eq!(dot_notifications.get(), 0);

        // Changing color and activating triggers a notification and renders cleanly.
        dot.update(vcx, |this, cx| {
            this.sync(dark.warning, true, cx);
        });
        assert_eq!(dot_notifications.get(), 1);
        dot.read_with(vcx, |this, _| {
            assert_eq!(this.color(), dark.warning);
            assert!(this.is_active());
        });

        // Deactivating stops animation cleanly.
        dot.update(vcx, |this, cx| {
            this.set_active(false, cx);
        });
        vcx.run_until_parked();
        dot.read_with(vcx, |this, _| assert!(!this.is_active()));

        let (caret, vcx2) = cx.add_window_view(|_window, _cx| {
            PulseCaret::new(light.accent, false).with_dimensions(px(8.0), px(15.0))
        });
        vcx2.run_until_parked();

        let caret_notifications = Rc::new(Cell::new(0usize));
        let caret_counter = Rc::clone(&caret_notifications);
        let _caret_sub = vcx2.update(|_window, cx| {
            cx.observe(&caret, move |_, _| {
                caret_counter.set(caret_counter.get() + 1);
            })
        });

        caret.update(vcx2, |this, cx| {
            this.sync(light.accent, false, cx);
        });
        assert_eq!(caret_notifications.get(), 0);

        caret.update(vcx2, |this, cx| {
            this.set_color(dark.accent, cx);
            this.set_active(true, cx);
        });
        assert!(caret_notifications.get() >= 1);
        caret.update(vcx2, |this, cx| {
            this.set_active(false, cx);
        });
        vcx2.run_until_parked();
    }
}
