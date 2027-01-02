//! Atomic JSON persistence for `~/.medal/desktop.json` storing [`DesktopPreferences`].

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use medal_app::paths::default_medal_home;
use medal_protocol::SessionId;
use uuid::Uuid;

use crate::state::types::{DesktopPreferences, WindowGeometry};
use crate::theme::metrics;

/// Maximum number of recent workspaces retained by default in `~/.medal/desktop.json`.
pub const DEFAULT_MAX_RECENT_WORKSPACES: usize = 20;

/// Maximum number of workspace -> last session mappings retained in `~/.medal/desktop.json`.
const MAX_LAST_SESSION_ENTRIES: usize = 64;

/// Default file path for Medal Desktop preferences (`~/.medal/desktop.json`).
pub fn default_preferences_path() -> PathBuf {
    default_medal_home().join("desktop.json")
}

/// Return clean default [`DesktopPreferences`] without touching disk.
pub fn load_default_preferences() -> DesktopPreferences {
    DesktopPreferences::default()
}

/// Load and sanitize [`DesktopPreferences`] from an explicit JSON file path.
pub fn load_preferences(path: &Path) -> io::Result<DesktopPreferences> {
    let raw = std::fs::read_to_string(path)?;
    let mut prefs: DesktopPreferences =
        serde_json::from_str(&raw).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    sanitize_preferences(&mut prefs);
    Ok(prefs)
}

/// Load [`DesktopPreferences`] from `path`, falling back to defaults when missing or corrupted.
///
/// When `path` exists but contains invalid JSON, preserves a sibling `.corrupt` backup before
/// returning defaults so a subsequent save never silently destroys unreadable user data.
pub fn load_preferences_or_default(path: &Path) -> DesktopPreferences {
    match load_preferences(path) {
        Ok(prefs) => prefs,
        Err(err) if err.kind() == ErrorKind::NotFound => DesktopPreferences::default(),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to load desktop preferences; falling back to defaults"
            );
            if err.kind() == ErrorKind::InvalidData {
                let mut backup = path.as_os_str().to_os_string();
                backup.push(".corrupt");
                let backup_path = PathBuf::from(backup);
                if !backup_path.exists() {
                    let _ = std::fs::copy(path, &backup_path);
                }
            }
            DesktopPreferences::default()
        }
    }
}

/// Load [`DesktopPreferences`] from `~/.medal/desktop.json`, falling back to defaults.
pub fn load_desktop_preferences() -> DesktopPreferences {
    let path = default_preferences_path();
    if !path.is_absolute() {
        return DesktopPreferences::default();
    }
    load_preferences_or_default(&path)
}

/// Atomically persist [`DesktopPreferences`] to `path` using a sibling temp file + `rename`.
pub fn save_preferences(path: &Path, prefs: &DesktopPreferences) -> io::Result<()> {
    let mut sanitized = prefs.clone();
    sanitize_preferences(&mut sanitized);

    let mut payload = serde_json::to_string_pretty(&sanitized)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    payload.push('\n');

    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let file_stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("desktop.json");
    let tmp_name = format!(".{file_stem}.tmp.{}.{}", std::process::id(), Uuid::now_v7());
    let tmp_path = parent.join(tmp_name);

    let write_result = write_temp_file(&tmp_path, payload.as_bytes());
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    sync_dir_best_effort(parent);
    Ok(())
}

/// Atomically persist [`DesktopPreferences`] to `~/.medal/desktop.json`.
pub fn save_desktop_preferences(prefs: &DesktopPreferences) -> io::Result<()> {
    let path = default_preferences_path();
    if !path.is_absolute() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "saving desktop preferences requires an absolute HOME directory",
        ));
    }
    save_preferences(&path, prefs)
}

/// Load [`DesktopPreferences`] on a Tokio blocking thread, falling back to defaults.
pub async fn load_preferences_async(path: PathBuf) -> DesktopPreferences {
    tokio::task::spawn_blocking(move || load_preferences_or_default(&path))
        .await
        .unwrap_or_default()
}

/// Atomically save [`DesktopPreferences`] on a Tokio blocking thread.
pub async fn save_preferences_async(path: PathBuf, prefs: DesktopPreferences) -> io::Result<()> {
    tokio::task::spawn_blocking(move || save_preferences(&path, &prefs))
        .await
        .map_err(|err| io::Error::other(format!("preference save task failed: {err}")))?
}

/// Clamp layout dimensions, drop non-finite window bounds, and deduplicate workspace lists.
pub fn sanitize_preferences(prefs: &mut DesktopPreferences) {
    if prefs.version == 0 {
        prefs.version = 1;
    }
    prefs.sidebar_width = clamp_finite(
        prefs.sidebar_width,
        metrics::SIDEBAR_MIN_WIDTH,
        metrics::SIDEBAR_MAX_WIDTH,
        metrics::SIDEBAR_DEFAULT_WIDTH,
    );
    prefs.inspector_width = clamp_finite(
        prefs.inspector_width,
        metrics::INSPECTOR_MIN_WIDTH,
        metrics::INSPECTOR_MAX_WIDTH,
        metrics::INSPECTOR_DEFAULT_WIDTH,
    );
    prefs.window_geometry = prefs.window_geometry.filter(is_valid_geometry);

    dedup_non_empty_paths(&mut prefs.recent_workspaces);
    prefs
        .recent_workspaces
        .truncate(DEFAULT_MAX_RECENT_WORKSPACES);
    dedup_non_empty_paths(&mut prefs.collapsed_workspaces);
    dedup_non_empty_strings(&mut prefs.enabled_models);
    prefs
        .last_session_by_workspace
        .retain(|ws, _| !ws.as_os_str().is_empty());
    evict_stale_last_sessions(prefs);
}

fn evict_stale_last_sessions(prefs: &mut DesktopPreferences) {
    while prefs.last_session_by_workspace.len() > MAX_LAST_SESSION_ENTRIES {
        // Evict entries outside `recent_workspaces` first, preferring the oldest UUIDv7 session.
        let evict_key = prefs
            .last_session_by_workspace
            .iter()
            .filter(|(ws, _)| !prefs.recent_workspaces.contains(ws))
            .min_by_key(|(_, sid)| sid.as_uuid().as_bytes().to_owned())
            .or_else(|| {
                prefs
                    .last_session_by_workspace
                    .iter()
                    .min_by_key(|(_, sid)| sid.as_uuid().as_bytes().to_owned())
            })
            .map(|(ws, _)| ws.clone());
        let Some(key) = evict_key else {
            break;
        };
        prefs.last_session_by_workspace.remove(&key);
    }
}

/// Normalize a workspace path lexically (collapsing `.` and trailing slashes) without hitting
/// the filesystem so window-close persistence never stalls on disconnected network mounts.
pub(crate) fn normalize_path_lexical(path: PathBuf) -> PathBuf {
    if path.as_os_str().is_empty() {
        return path;
    }
    path.components().collect()
}

fn dedup_non_empty_paths(paths: &mut Vec<PathBuf>) {
    let mut deduped = Vec::with_capacity(paths.len());
    for ws in paths.drain(..) {
        if ws.as_os_str().is_empty() {
            continue;
        }
        let normalized = normalize_path_lexical(ws);
        if !deduped.contains(&normalized) {
            deduped.push(normalized);
        }
    }
    *paths = deduped;
}

fn dedup_non_empty_strings(items: &mut Vec<String>) {
    let mut deduped = Vec::with_capacity(items.len());
    for raw in items.drain(..) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let owned = trimmed.to_owned();
        if !deduped.contains(&owned) {
            deduped.push(owned);
        }
    }
    *items = deduped;
}

/// Move `workspace` to the front of [`DesktopPreferences::recent_workspaces`] and cap length.
pub fn record_recent_workspace(
    prefs: &mut DesktopPreferences,
    workspace: PathBuf,
    max_recent: usize,
) {
    if workspace.as_os_str().is_empty() {
        return;
    }
    let normalized = normalize_path_lexical(workspace);
    prefs
        .recent_workspaces
        .retain(|existing| existing != &normalized);
    prefs.recent_workspaces.insert(0, normalized);
    if max_recent > 0 {
        prefs.recent_workspaces.truncate(max_recent);
    } else {
        prefs.recent_workspaces.clear();
    }
}

/// Record the most recently active [`SessionId`] for `workspace`.
pub fn record_last_session(
    prefs: &mut DesktopPreferences,
    workspace: PathBuf,
    session_id: SessionId,
) {
    if workspace.as_os_str().is_empty() {
        return;
    }
    let normalized = normalize_path_lexical(workspace);
    prefs
        .last_session_by_workspace
        .insert(normalized, session_id);
}

fn clamp_finite(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

fn is_valid_geometry(geom: &WindowGeometry) -> bool {
    geom.x.is_finite()
        && geom.y.is_finite()
        && geom.width.is_finite()
        && geom.height.is_finite()
        && geom.width >= metrics::WINDOW_MIN_WIDTH
        && geom.height >= metrics::WINDOW_MIN_HEIGHT
}

fn write_temp_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn sync_dir_best_effort(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use crate::state::types::{InspectorTab, ThemePreference};

    use super::*;

    #[test]
    fn atomic_save_and_load_round_trip_without_leaving_temp_files() {
        let dir = tempdir().expect("create tempdir");
        let path = dir.path().join("nested").join("desktop.json");
        let sid = SessionId::new();

        let mut prefs = DesktopPreferences {
            theme: ThemePreference::Dark,
            sidebar_visible: false,
            sidebar_width: 310.0,
            inspector_visible: true,
            inspector_width: 420.0,
            active_inspector_tab: InspectorTab::Terminal,
            window_geometry: Some(WindowGeometry {
                x: 80.0,
                y: 60.0,
                width: 1440.0,
                height: 920.0,
            }),
            notifications_enabled: false,
            ..DesktopPreferences::default()
        };
        record_recent_workspace(&mut prefs, dir.path().to_path_buf(), 8);
        record_last_session(&mut prefs, dir.path().to_path_buf(), sid);

        save_preferences(&path, &prefs).expect("save preferences");
        let loaded = load_preferences(&path).expect("load saved preferences");
        assert_eq!(loaded, prefs);

        // Overwrite atomically and ensure no stray `.tmp` files remain.
        let mut updated = loaded;
        updated.theme = ThemePreference::Light;
        save_preferences(&path, &updated).expect("overwrite preferences");
        let reloaded = load_preferences(&path).expect("reload updated preferences");
        assert_eq!(reloaded.theme, ThemePreference::Light);

        let entries: Vec<String> = std::fs::read_dir(dir.path().join("nested"))
            .expect("read parent dir")
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["desktop.json".to_owned()]);
    }

    #[test]
    fn missing_and_corrupted_files_fall_back_to_defaults() {
        let dir = tempdir().expect("create tempdir");
        let missing = dir.path().join("missing.json");
        assert_eq!(
            load_preferences_or_default(&missing),
            DesktopPreferences::default()
        );

        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, "{not valid json").expect("write corrupt file");
        assert_eq!(
            load_preferences_or_default(&corrupt),
            DesktopPreferences::default()
        );
    }

    #[test]
    fn sanitizes_out_of_range_widths_geometry_and_duplicate_workspaces() {
        let mut prefs = DesktopPreferences {
            version: 0,
            sidebar_width: 9999.0,
            inspector_width: f32::NAN,
            window_geometry: Some(WindowGeometry {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            }),
            recent_workspaces: vec![
                PathBuf::from("/tmp/ws-a"),
                PathBuf::from(""),
                PathBuf::from("/tmp/ws-a"),
                PathBuf::from("/tmp/ws-b"),
            ],
            collapsed_workspaces: vec![
                PathBuf::from("/tmp/ws-b"),
                PathBuf::from(""),
                PathBuf::from("/tmp/ws-b"),
                PathBuf::from("/tmp/ws-c"),
            ],
            ..DesktopPreferences::default()
        };

        sanitize_preferences(&mut prefs);
        assert_eq!(prefs.version, 1);
        assert!((prefs.sidebar_width - metrics::SIDEBAR_MAX_WIDTH).abs() < f32::EPSILON);
        assert!((prefs.inspector_width - metrics::INSPECTOR_DEFAULT_WIDTH).abs() < f32::EPSILON);
        assert!(prefs.window_geometry.is_none());
        assert_eq!(
            prefs.recent_workspaces,
            vec![PathBuf::from("/tmp/ws-a"), PathBuf::from("/tmp/ws-b")]
        );
        assert_eq!(
            prefs.collapsed_workspaces,
            vec![PathBuf::from("/tmp/ws-b"), PathBuf::from("/tmp/ws-c")]
        );

        let mut model_prefs = DesktopPreferences {
            enabled_models: vec![
                "  anthropic/claude-sonnet-5-6  ".to_owned(),
                String::new(),
                "   ".to_owned(),
                "anthropic/claude-sonnet-5-6".to_owned(),
                "openai/gpt-6.3".to_owned(),
            ],
            ..DesktopPreferences::default()
        };
        sanitize_preferences(&mut model_prefs);
        assert_eq!(
            model_prefs.enabled_models,
            vec![
                "anthropic/claude-sonnet-5-6".to_owned(),
                "openai/gpt-6.3".to_owned(),
            ]
        );
    }

    #[test]
    fn loads_legacy_preferences_file_without_collapsed_workspaces() {
        let dir = tempdir().expect("create tempdir");
        let path = dir.path().join("desktop.json");
        let legacy_payload = r#"{
            "version": 1,
            "theme": "light",
            "sidebar_visible": true,
            "sidebar_width": 248.0,
            "inspector_visible": false,
            "inspector_width": 420.0,
            "active_inspector_tab": "changes",
            "recent_workspaces": ["/tmp/ws-a"],
            "last_session_by_workspace": {},
            "notifications_enabled": false
        }"#;
        std::fs::write(&path, legacy_payload).expect("write legacy desktop.json");

        let loaded = load_preferences(&path).expect("load legacy preferences");
        assert_eq!(loaded.theme, ThemePreference::Light);
        assert!(!loaded.notifications_enabled);
        assert_eq!(loaded.recent_workspaces, vec![PathBuf::from("/tmp/ws-a")]);
        assert_eq!(loaded.collapsed_workspaces, Vec::<PathBuf>::new());
    }

    #[test]
    fn recent_workspaces_moves_reopened_entry_to_front_and_enforces_cap() {
        let mut prefs = DesktopPreferences::default();
        record_recent_workspace(&mut prefs, PathBuf::from("/nonexistent/one"), 2);
        record_recent_workspace(&mut prefs, PathBuf::from("/nonexistent/two"), 2);
        record_recent_workspace(&mut prefs, PathBuf::from("/nonexistent/three"), 2);
        assert_eq!(
            prefs.recent_workspaces,
            vec![
                PathBuf::from("/nonexistent/three"),
                PathBuf::from("/nonexistent/two"),
            ]
        );

        record_recent_workspace(&mut prefs, PathBuf::from("/nonexistent/two"), 2);
        assert_eq!(
            prefs.recent_workspaces,
            vec![
                PathBuf::from("/nonexistent/two"),
                PathBuf::from("/nonexistent/three"),
            ]
        );
    }

    #[tokio::test]
    async fn async_save_and_load_round_trip() {
        let dir = tempdir().expect("create tempdir");
        let path = dir.path().join("desktop.json");
        let prefs = DesktopPreferences {
            sidebar_visible: false,
            ..DesktopPreferences::default()
        };
        save_preferences_async(path.clone(), prefs.clone())
            .await
            .expect("save async");
        let loaded = load_preferences_async(path).await;
        assert_eq!(loaded, prefs);
    }

    #[test]
    fn last_session_eviction_preserves_recent_workspaces_even_with_early_alpha_paths() {
        let mut prefs = DesktopPreferences::default();
        let active_alpha = PathBuf::from("/aaa/active-project");
        let active_sid = SessionId::new();
        record_recent_workspace(
            &mut prefs,
            active_alpha.clone(),
            DEFAULT_MAX_RECENT_WORKSPACES,
        );
        record_last_session(&mut prefs, active_alpha.clone(), active_sid);

        for idx in 0..80 {
            let ws = PathBuf::from(format!("/zzz/old-project-{idx:03}"));
            record_last_session(&mut prefs, ws, SessionId::new());
        }

        sanitize_preferences(&mut prefs);
        assert_eq!(
            prefs.last_session_by_workspace.len(),
            MAX_LAST_SESSION_ENTRIES
        );
        assert_eq!(
            prefs.last_session_by_workspace.get(&active_alpha),
            Some(&active_sid),
            "recent workspace must not be evicted in favor of stale entries"
        );
    }
}
