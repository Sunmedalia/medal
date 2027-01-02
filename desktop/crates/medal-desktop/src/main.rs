//! Binary entrypoint for the Medal pure-Rust bare-GPUI native macOS desktop client.

use std::path::PathBuf;

use gpui::{App, Application};
use medal_desktop::runtime::TokioRuntime;
use medal_desktop::runtime::persistence::load_desktop_preferences;
use medal_desktop::state::WindowRegistry;
use medal_desktop::state::types::DesktopPreferences;
use medal_desktop::ui::primitives::syntax::prewarm_syntax_highlighter;
use medal_desktop::ui::shell::{actions, open_medal_window, register_app_menus_and_keybindings};

/// Per-window cascade offset in logical pixels when opening additional Medal windows.
const WINDOW_CASCADE_STEP: f32 = 28.0;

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
        WindowRegistry::init_global(cx);

        register_app_menus_and_keybindings(cx);
        cx.on_action(|_: &actions::Quit, cx| {
            cx.quit();
        });
        cx.on_action(|_: &actions::NewWindow, cx| {
            let preferences = load_desktop_preferences();
            let workspace = resolve_initial_workspace(&preferences);
            let step_count = u16::try_from(cx.windows().len().min(8)).unwrap_or(1);
            let cascade = f32::from(step_count) * WINDOW_CASCADE_STEP;
            if let Err(err) = open_medal_window(workspace, None, cascade, cx) {
                tracing::error!(error = %err, "failed to open new Medal Desktop window");
            }
        });

        let preferences = load_desktop_preferences();
        let initial_workspace = resolve_initial_workspace(&preferences);

        if let Err(err) = open_medal_window(initial_workspace, None, 0.0, cx) {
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
