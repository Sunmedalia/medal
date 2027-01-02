//! Binary entrypoint for the Medal pure-Rust bare-GPUI native macOS desktop client.

use std::path::PathBuf;

use gpui::{
    App, AppContext as _, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, point,
    px, size,
};
use medal_desktop::runtime::TokioRuntime;
use medal_desktop::runtime::persistence::load_desktop_preferences;
use medal_desktop::state::types::DesktopPreferences;
use medal_desktop::theme::{MedalTheme, metrics};
use medal_desktop::ui::primitives::syntax::prewarm_syntax_highlighter;
use medal_desktop::ui::shell::{MainShell, actions, register_app_menus_and_keybindings};

/// Minimum logical window width in pixels.
const WINDOW_MIN_WIDTH: f32 = 860.0;
/// Minimum logical window height in pixels.
const WINDOW_MIN_HEIGHT: f32 = 580.0;

fn main() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_env("MEDAL_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();

    prewarm_syntax_highlighter();

    Application::new().run(|cx: &mut App| {
        if let Err(err) = TokioRuntime::init_global(cx) {
            tracing::error!(error = %err, "failed to initialize Tokio runtime");
            cx.quit();
            return;
        }

        register_app_menus_and_keybindings(cx);
        cx.on_action(|_: &actions::Quit, cx| {
            cx.quit();
        });

        let preferences = load_desktop_preferences();
        let initial_workspace = resolve_initial_workspace(&preferences);
        let bounds = resolve_window_bounds(&preferences, cx);

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Medal".into()),
                appears_transparent: true,
                traffic_light_position: Some(MedalTheme::traffic_light_position()),
            }),
            window_min_size: Some(size(px(WINDOW_MIN_WIDTH), px(WINDOW_MIN_HEIGHT))),
            app_id: Some("dev.sunmedalia.medal.desktop".to_owned()),
            ..Default::default()
        };

        if let Err(err) = cx.open_window(options, |window, cx| {
            cx.new(|cx| MainShell::new(preferences, initial_workspace, window, cx))
        }) {
            tracing::error!(error = %err, "failed to open Medal Desktop window");
            cx.quit();
            return;
        }
        cx.activate(true);
    });
}

fn resolve_initial_workspace(preferences: &DesktopPreferences) -> PathBuf {
    if let Some(arg) = std::env::args_os().nth(1) {
        let candidate = PathBuf::from(arg);
        if candidate.is_file()
            && let Some(parent) = candidate.parent()
        {
            return std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        }
        if candidate.is_dir() {
            return std::fs::canonicalize(&candidate).unwrap_or(candidate);
        }
        if !candidate.as_os_str().is_empty() {
            return candidate;
        }
    }

    if let Some(recent) = preferences
        .recent_workspaces
        .iter()
        .find(|path| path.is_dir())
    {
        return std::fs::canonicalize(recent).unwrap_or_else(|_| recent.clone());
    }

    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn resolve_window_bounds(preferences: &DesktopPreferences, cx: &App) -> Bounds<gpui::Pixels> {
    if let Some(geom) = preferences.window_geometry
        && geom.x.is_finite()
        && geom.y.is_finite()
        && geom.width.is_finite()
        && geom.height.is_finite()
        && geom.width >= WINDOW_MIN_WIDTH
        && geom.height >= WINDOW_MIN_HEIGHT
    {
        return Bounds::new(
            point(px(geom.x), px(geom.y)),
            size(px(geom.width), px(geom.height)),
        );
    }

    Bounds::centered(
        None,
        size(
            px(metrics::WINDOW_DEFAULT_WIDTH),
            px(metrics::WINDOW_DEFAULT_HEIGHT),
        ),
        cx,
    )
}
