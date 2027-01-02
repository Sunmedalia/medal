//! Binary entrypoint for the Medal pure-Rust bare-GPUI desktop client.

use gpui::{
    App, AppContext as _, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px,
    size,
};
use medal_desktop::theme::{MedalTheme, metrics};
use medal_desktop::ui::shell::MainShell;

fn main() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();

    Application::new().run(|cx: &mut App| {
        let bounds = Bounds::centered(
            None,
            size(
                px(metrics::WINDOW_DEFAULT_WIDTH),
                px(metrics::WINDOW_DEFAULT_HEIGHT),
            ),
            cx,
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Medal".into()),
                appears_transparent: true,
                traffic_light_position: Some(MedalTheme::traffic_light_position()),
            }),
            window_min_size: Some(size(
                px(metrics::WINDOW_MIN_WIDTH),
                px(metrics::WINDOW_MIN_HEIGHT),
            )),
            app_id: Some("dev.medal.desktop".to_owned()),
            ..Default::default()
        };

        if let Err(err) = cx.open_window(options, |window, cx| {
            cx.new(|cx| MainShell::new(window, cx))
        }) {
            tracing::error!(%err, "failed to open Medal Desktop window");
        }
        cx.activate(true);
    });
}
