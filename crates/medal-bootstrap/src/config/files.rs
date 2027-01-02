//! TOML parsing, trust verification and comment-preserving edits.
use super::{
    CliError, FileConfig, TuiFileConfig, default_trusted_projects_path, detect_unknown_config_keys,
    is_project_config_trusted_at, record_project_config_trust_at,
};
use std::io::ErrorKind;
use std::path::Path;
use tempfile::NamedTempFile;
fn parse_toml_str(path: &Path, raw: &str) -> Result<FileConfig, CliError> {
    let mut parsed: FileConfig = toml::from_str(raw)
        .map_err(|err| CliError::Parse(format!("failed to parse '{}': {err}", path.display())))?;
    let warnings = detect_unknown_config_keys(raw, &path.display().to_string());
    for warn in &warnings {
        tracing::warn!("{warn}");
    }
    parsed.unknown_key_warnings = warnings;
    Ok(parsed)
}

/// 从磁盘读取并解析 TOML 配置文件；当文件不存在时返回 `Ok(None)`，并检测未知配置键。
pub fn load_toml_file(path: &Path) -> Result<Option<FileConfig>, CliError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CliError::Io(err)),
    };
    parse_toml_str(path, &raw).map(Some)
}

/// 宽松读取并解析 TOML 配置文件（供交互式 TUI 启动时收集坏配置供 `/doctor` 修复），同时检测未知键。
pub fn load_toml_file_lenient(path: &Path) -> (Option<FileConfig>, Option<String>) {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return (None, None),
        Err(err) => {
            return (
                None,
                Some(format!("failed to read '{}': {err}", path.display())),
            );
        }
    };
    match toml::from_str::<FileConfig>(&raw) {
        Ok(mut parsed) => {
            let warnings = detect_unknown_config_keys(&raw, &path.display().to_string());
            for warn in &warnings {
                tracing::warn!("{warn}");
            }
            parsed.unknown_key_warnings = warnings;
            (Some(parsed), None)
        }
        Err(err) => (
            None,
            Some(format!("failed to parse '{}': {err}", path.display())),
        ),
    }
}

/// 结合持久化 SHA-256 信任存储加载工作区 `.medal.toml`：
/// - `explicit_trust == true`（`--trust-project-config`）时加载 `.medal.toml`，并在 `persist_trust`
///   允许时将摘要写入 `<medal_home>/trusted_projects.json`；
/// - `explicit_trust == false` 时，仅当 `.medal.toml` 内容 SHA-256 与持久化记录一致才信任加载；
///   任何内容变更都会使既有信任立即失效。
pub fn load_project_config_with_trust(
    workspace_root: &Path,
    medal_home: &Path,
    explicit_trust: bool,
    persist_trust: bool,
) -> Result<(Option<FileConfig>, bool), CliError> {
    let proj_path = workspace_root.join(".medal.toml");
    let raw_bytes = match std::fs::read(&proj_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok((None, explicit_trust)),
        Err(err) => return Err(CliError::Io(err)),
    };

    let trust_store_path = medal_home
        .is_absolute()
        .then(|| default_trusted_projects_path(medal_home));

    if explicit_trust {
        let raw_str = std::str::from_utf8(&raw_bytes).map_err(|err| {
            CliError::Parse(format!(
                "failed to read '{}' as UTF-8: {err}",
                proj_path.display()
            ))
        })?;
        let parsed = parse_toml_str(&proj_path, raw_str)?;
        if persist_trust
            && let Some(ref store_path) = trust_store_path
            && let Err(err) = record_project_config_trust_at(store_path, workspace_root, &raw_bytes)
        {
            tracing::warn!(%err, path = %store_path.display(), "failed to persist project config trust");
        }
        return Ok((Some(parsed), true));
    }

    if let Some(ref store_path) = trust_store_path
        && is_project_config_trusted_at(store_path, workspace_root, &raw_bytes)
    {
        let raw_str = std::str::from_utf8(&raw_bytes).map_err(|err| {
            CliError::Parse(format!(
                "failed to read '{}' as UTF-8: {err}",
                proj_path.display()
            ))
        })?;
        let parsed = parse_toml_str(&proj_path, raw_str)?;
        return Ok((Some(parsed), true));
    }

    Ok((None, false))
}

/// 使用 `toml_edit` 无损持久化 `[tui].show_live_thinking`（保留用户注释与其它键）。
pub fn persist_tui_setting_show_live_thinking(
    config_path: &Path,
    enabled: bool,
) -> Result<FileConfig, CliError> {
    let mut cfg = load_toml_file(config_path)?.unwrap_or_default();
    let tui_entry = cfg.tui.get_or_insert_with(TuiFileConfig::default);
    tui_entry.show_live_thinking = Some(enabled);
    edit_config_field(config_path, "tui", Some("show_live_thinking"), &cfg)
}

/// 使用 `toml_edit` 无损持久化 `[tui.theme]`（保留用户注释与其它键）。
pub fn persist_tui_theme(
    config_path: &Path,
    theme: &medal_protocol::preferences::ThemeConfig,
) -> Result<FileConfig, CliError> {
    let mut cfg = load_toml_file(config_path)?.unwrap_or_default();
    let tui_entry = cfg.tui.get_or_insert_with(TuiFileConfig::default);
    tui_entry.theme = Some(theme.clone());
    edit_config_field(config_path, "tui", Some("theme"), &cfg)
}

/// 以原子临时文件方式将 [`FileConfig`] 序列化并持久化为 TOML 配置文件。
pub fn save_toml_file(path: &Path, cfg: &FileConfig) -> Result<(), CliError> {
    let body = toml::to_string_pretty(cfg)
        .map_err(|err| CliError::Parse(format!("failed to serialize config TOML: {err}")))?;
    write_toml(path, &body)
}

/// 仅替换被编辑的字段，保留用户注释、未知字段及其它模型。
pub fn edit_config_field(
    path: &Path,
    key: &str,
    subkey: Option<&str>,
    cfg: &FileConfig,
) -> Result<FileConfig, CliError> {
    edit_config_fields(path, &[(key, subkey)], cfg)
}

/// 在单个原子写盘周期内批量更新或移除多个配置字段，避免拆写产生半截状态。
pub fn edit_config_fields(
    path: &Path,
    edits: &[(&str, Option<&str>)],
    cfg: &FileConfig,
) -> Result<FileConfig, CliError> {
    ConfigEdit::read(path)?.save_fields(edits, cfg)
}

fn render_fields(
    path: &Path,
    raw: &str,
    edits: &[(&str, Option<&str>)],
    cfg: &FileConfig,
) -> Result<(String, FileConfig), CliError> {
    use toml_edit::DocumentMut;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| CliError::Parse(e.to_string()))?;
    let updated = toml::to_string(cfg)
        .map_err(|e| CliError::Parse(e.to_string()))?
        .parse::<DocumentMut>()
        .map_err(|e| CliError::Parse(e.to_string()))?;
    for &(key, subkey) in edits {
        if let Some(sub) = subkey {
            let next_val = updated
                .get(key)
                .and_then(|item| item.as_table_like())
                .and_then(|t| t.get(sub))
                .cloned();
            match next_val {
                Some(val) => {
                    if !doc.contains_key(key) {
                        doc[key] = toml_edit::Item::Table(toml_edit::Table::new());
                    }
                    let table = doc[key].as_table_like_mut().ok_or_else(|| {
                        CliError::Parse(format!("expected a '{key}' table in {}", path.display()))
                    })?;
                    table.insert(sub, val);
                }
                None => {
                    if let Some(table) = doc.get_mut(key).and_then(|i| i.as_table_like_mut()) {
                        table.remove(sub);
                    }
                }
            }
        } else if let Some(value) = updated.get(key) {
            doc[key] = value.clone();
        } else {
            doc.remove(key);
        }
    }
    let body = doc.to_string();
    let parsed = toml::from_str(&body).map_err(|e| CliError::Parse(e.to_string()))?;
    Ok((body, parsed))
}

/// Stage an edit without publishing a file or changing the host's cached layer.
pub fn stage_config_field(
    path: &Path,
    key: &str,
    subkey: Option<&str>,
    cfg: &FileConfig,
) -> Result<(FileConfig, medal_core::RuntimeWrite), CliError> {
    ConfigEdit::read(path)?.field(key, subkey, cfg)
}

/// Keep the original bytes through read-modify-write so concurrent edits to
/// lists or custom model entries cannot be lost between parsing and staging.
pub struct ConfigEdit {
    path: std::path::PathBuf,
    before: Option<String>,
}

impl std::fmt::Debug for ConfigEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigEdit")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ConfigEdit {
    pub(crate) fn read(path: &Path) -> Result<Self, CliError> {
        Ok(Self {
            path: path.to_owned(),
            before: read_config(path)?,
        })
    }

    pub(crate) fn parsed(&self) -> Result<Option<FileConfig>, CliError> {
        self.before
            .as_deref()
            .map(|raw| parse_toml_str(&self.path, raw))
            .transpose()
    }

    pub(crate) fn save_fields(
        self,
        edits: &[(&str, Option<&str>)],
        cfg: &FileConfig,
    ) -> Result<FileConfig, CliError> {
        let before = self.before.as_deref();
        let (body, parsed) = render_fields(&self.path, before.unwrap_or_default(), edits, cfg)?;
        replace_config(&self.path, before, Some(&body))?;
        Ok(parsed)
    }

    /// Stage a field against the same bytes used to prepare the live configuration.
    pub fn field(
        self,
        key: &str,
        subkey: Option<&str>,
        cfg: &FileConfig,
    ) -> Result<(FileConfig, medal_core::RuntimeWrite), CliError> {
        self.stage(|path, raw| render_fields(path, raw, &[(key, subkey)], cfg))
    }

    /// Save multiple fields under `.medal-config.lock` with CAS verification and return a locked
    /// CAS rollback closure restoring the exact pre-edit bytes (or deleting if newly created).
    pub(crate) fn save_fields_with_rollback(
        self,
        edits: &[(&str, Option<&str>)],
        cfg: &FileConfig,
    ) -> Result<(FileConfig, impl FnOnce() -> Result<(), CliError> + use<>), CliError> {
        let before = self.before;
        let (after, parsed) = render_fields(
            &self.path,
            before.as_deref().unwrap_or_default(),
            edits,
            cfg,
        )?;
        replace_config(&self.path, before.as_deref(), Some(&after))?;
        let path = self.path;
        Ok((parsed, move || {
            replace_config(&path, Some(&after), before.as_deref())
        }))
    }

    pub(crate) fn stage(
        self,
        render: impl FnOnce(&Path, &str) -> Result<(String, FileConfig), CliError>,
    ) -> Result<(FileConfig, medal_core::RuntimeWrite), CliError> {
        let before = self.before;
        let (after, parsed) = render(&self.path, before.as_deref().unwrap_or_default())?;
        let path = self.path;
        let replace = |path: &Path, expected: Option<&str>, new: Option<&str>| {
            replace_config(path, expected, new).map_err(|e| medal_core::CoreError::Config {
                message: e.to_string(),
            })
        };
        Ok((
            parsed,
            medal_core::RuntimeWrite::new(move || {
                replace(&path, before.as_deref(), Some(&after))?;
                Ok(move || replace(&path, Some(&after), before.as_deref()))
            }),
        ))
    }
}

fn read_config(path: &Path) -> Result<Option<String>, CliError> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn replace_config(path: &Path, expected: Option<&str>, new: Option<&str>) -> Result<(), CliError> {
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(".medal-config.lock"))?;
    let mut lock = fd_lock::RwLock::new(lock);
    let _guard = lock.try_write()?;
    if read_config(path)?.as_deref() != expected {
        return Err(CliError::Config(format!(
            "{} changed during update. Reload and retry",
            path.display()
        )));
    }
    match new {
        Some(body) => write_toml(path, body),
        None => Ok(std::fs::remove_file(path)?),
    }
}

fn write_toml(path: &Path, body: &str) -> Result<(), CliError> {
    use std::io::Write as _;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(body.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| CliError::Io(err.error))?;
    Ok(())
}

/// Write only the selected name and its managed profile. Leave other hooks and comments intact.
pub fn save_approver(
    path: &Path,
    name: &str,
    profile: Option<&crate::reviewer::Reviewer>,
) -> Result<FileConfig, CliError> {
    upsert_approver_profile(path, name, profile, true)
}

/// Add or update an approval profile in `[approval.providers.<name>]`, optionally selecting it as active.
pub fn upsert_approver_profile(
    path: &Path,
    name: &str,
    profile: Option<&crate::reviewer::Reviewer>,
    set_active: bool,
) -> Result<FileConfig, CliError> {
    let before = read_config(path)?;
    let body = render_approver_config(
        before.as_deref().unwrap_or_default(),
        name,
        profile,
        set_active,
    )?;
    let parsed = parse_toml_str(path, &body)?;
    replace_config(path, before.as_deref(), Some(&body))?;
    Ok(parsed)
}

/// Render only the requested changes when raw is empty, without exposing other user settings.
pub fn render_approver_config(
    raw: &str,
    name: &str,
    profile: Option<&crate::reviewer::Reviewer>,
    set_active: bool,
) -> Result<String, CliError> {
    use toml_edit::{DocumentMut, Item, Table};
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| CliError::Parse(e.to_string()))?;
    let section = doc
        .entry("approval")
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| CliError::Parse("expected an approval table".into()))?;
    if set_active {
        section.insert("provider", toml_edit::value(name));
    }
    if let Some(choice) = profile {
        if section.get("providers").is_none() {
            let mut profiles = Table::new();
            profiles.set_implicit(true);
            section.insert("providers", Item::Table(profiles));
        }
        let profiles = section
            .get_mut("providers")
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| CliError::Parse("expected an approval.providers table".into()))?;
        let entry = toml::to_string(choice)
            .map_err(|e| CliError::Parse(e.to_string()))?
            .parse::<DocumentMut>()
            .map_err(|e| CliError::Parse(e.to_string()))?;
        profiles.insert(name, Item::Table(entry.into_table()));
    }
    Ok(doc.to_string())
}

/// Remove `[approval.providers.<name>]` from config, resetting `approval.provider` to `"human"` if active.
pub fn remove_approver_profile(path: &Path, name: &str) -> Result<bool, CliError> {
    use toml_edit::{DocumentMut, Item};
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| CliError::Parse(e.to_string()))?;
    let Some(section) = doc.get_mut("approval").and_then(Item::as_table_like_mut) else {
        return Ok(false);
    };
    let removed = section
        .get_mut("providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.remove(name))
        .is_some();
    if section.get("provider").and_then(Item::as_str) == Some(name) {
        section.insert("provider", toml_edit::value("human"));
    } else if !removed {
        return Ok(false);
    }
    let body = doc.to_string();
    let _ = parse_toml_str(path, &body)?;
    replace_config(path, Some(&raw), Some(&body))?;
    Ok(true)
}
