//! Minimal themed root workbench shell (fully assembled in Wave 3 `app-assembly`).

use gpui::{
    Context, IntoElement, ParentElement as _, Render, Styled as _, Subscription, Window, div, px,
};

use crate::theme::{MedalTheme, metrics};
use crate::ui::primitives::{BadgeTone, chrome};

/// Root GPUI view hosting the Medal Desktop workbench window.
#[derive(Debug)]
pub struct MainShell {
    theme: MedalTheme,
    _appearance_subscription: Subscription,
}

impl MainShell {
    /// Create the root shell synced to the window's live macOS appearance.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = MedalTheme::for_appearance(window.appearance());
        cx.set_global(theme);

        let appearance_subscription = cx.observe_window_appearance(window, |this, window, cx| {
            let next = MedalTheme::for_appearance(window.appearance());
            this.theme = next;
            cx.set_global(next);
            cx.notify();
        });

        Self {
            theme,
            _appearance_subscription: appearance_subscription,
        }
    }
}

impl Render for MainShell {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.bg_canvas)
            .text_color(theme.text_primary)
            .font_family(MedalTheme::ui_font())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .h(MedalTheme::titlebar_height())
                    .pl(MedalTheme::traffic_light_inset_left())
                    .pr(MedalTheme::space_3())
                    .bg(theme.bg_sidebar)
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .text_color(theme.text_primary)
                                    .child("Medal Desktop"),
                            )
                            .child(chrome::pill("GPUI 0.2.2", BadgeTone::Accent, &theme)),
                    )
                    .child(chrome::kbd_hint("⌘P", &theme)),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(metrics::SPACE_6))
                    .child(
                        chrome::card_shell(&theme)
                            .p(MedalTheme::space_4())
                            .gap(MedalTheme::space_2())
                            .child(
                                div()
                                    .text_size(MedalTheme::text_lg())
                                    .text_color(theme.text_primary)
                                    .child("Medal Workbench Scaffold Ready"),
                            )
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .text_color(theme.text_secondary)
                                    .child("Pure-Rust bare GPUI contracts frozen for Wave 1–3."),
                            ),
                    ),
            )
    }
}
