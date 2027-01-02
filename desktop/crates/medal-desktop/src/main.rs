//! Binary entrypoint for the Medal pure-Rust bare-GPUI native macOS desktop client.

use std::path::PathBuf;

use gpui::{App, Application};
use medal_desktop::assets::MedalAssets;
use medal_desktop::runtime::TokioRuntime;

use medal_desktop::state::WindowRegistry;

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

    Application::new()
        .with_assets(MedalAssets)
        .run(|cx: &mut App| {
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
                let step_count = u16::try_from(cx.windows().len().min(8)).unwrap_or(1);
                let cascade = f32::from(step_count) * WINDOW_CASCADE_STEP;
                if let Err(err) = open_medal_window(None, None, cascade, cx) {
                    tracing::error!(error = %err, "failed to open new Medal Desktop window");
                }
            });

            let initial_workspace = std::env::args_os()
                .nth(1)
                .and_then(|arg| explicit_workspace(PathBuf::from(arg)));

            if let Err(err) = open_medal_window(initial_workspace, None, 0.0, cx) {
                tracing::error!(error = %err, "failed to open Medal Desktop window");
                cx.quit();
                return;
            }
            cx.activate(true);
        });
}

fn explicit_workspace(path: PathBuf) -> Option<PathBuf> {
    let path = std::fs::canonicalize(path).ok()?;
    if path.is_dir() {
        Some(path)
    } else {
        path.parent().map(std::path::Path::to_path_buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_only_accepts_explicit_existing_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(explicit_workspace(dir.path().join("missing")), None);
        let file = dir.path().join("hello");
        std::fs::write(&file, "test").unwrap();
        assert_eq!(
            explicit_workspace(file),
            Some(dir.path().canonicalize().unwrap())
        );
    }
}
