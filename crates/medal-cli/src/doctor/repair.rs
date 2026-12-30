use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::{AuthStore, repair_auth_permissions, save_auth_store};
use crate::config::{ResolvedConfig, default_starter_config, save_toml_file};
use crate::error::CliError;

use super::RepairActionKind;
use super::checks::find_corrupted_session_files;

/// 执行纯本地磁盘/权限/隔离类的安全修复动作并返回人类可读执行结果。
pub fn execute_local_repair(
    action: &RepairActionKind,
    cfg: &ResolvedConfig,
    global_config_path: &Path,
    auth_path: &Path,
) -> Result<String, CliError> {
    match action {
        RepairActionKind::InitGlobalConfig => {
            save_toml_file(global_config_path, &default_starter_config())?;
            Ok(format!(
                "created default config at {}",
                global_config_path.display()
            ))
        }
        RepairActionKind::RepairGlobalConfig => {
            let backup = backup_corrupted_file(global_config_path)?;
            save_toml_file(global_config_path, &default_starter_config())?;
            Ok(match backup {
                Some(b) => format!(
                    "backed up broken config to {} and wrote clean defaults",
                    b.display()
                ),
                None => format!(
                    "wrote clean default config to {}",
                    global_config_path.display()
                ),
            })
        }
        RepairActionKind::RepairAuthFile => {
            let backup = backup_corrupted_file(auth_path)?;
            save_auth_store(auth_path, &AuthStore::default())?;
            Ok(match backup {
                Some(b) => format!(
                    "backed up broken auth store to {} and rebuilt 0600 auth.json",
                    b.display()
                ),
                None => format!("rebuilt 0600 auth.json at {}", auth_path.display()),
            })
        }
        RepairActionKind::FixAuthPermissions => {
            repair_auth_permissions(auth_path)?;
            Ok(format!(
                "set permissions of {} to 0600",
                auth_path.display()
            ))
        }
        RepairActionKind::RemoveCorruptedCache => {
            if cfg.cache_path.exists() {
                std::fs::remove_file(&cfg.cache_path)?;
                Ok(format!(
                    "removed corrupted cache {}; falling back to built-in catalog",
                    cfg.cache_path.display()
                ))
            } else {
                Ok("cache file already absent".to_owned())
            }
        }
        RepairActionKind::EnsureMedalDirs => {
            std::fs::create_dir_all(&cfg.session_dir)?;
            std::fs::create_dir_all(cfg.medal_home.join("logs"))?;
            Ok(format!(
                "ensured {} and logs directory exist",
                cfg.session_dir.display()
            ))
        }
        RepairActionKind::QuarantineCorruptedSessions { .. } => {
            let broken = find_corrupted_session_files(&cfg.session_dir);
            if broken.is_empty() {
                return Ok("no corrupted session files found".to_owned());
            }
            let quarantine_dir = cfg.session_dir.join("corrupted");
            std::fs::create_dir_all(&quarantine_dir)?;
            let mut moved = 0usize;
            for src in broken {
                if let Some(name) = src.file_name() {
                    let mut dst = quarantine_dir.join(name);
                    if dst.exists() {
                        let ts = epoch_secs();
                        let stem = src
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("session");
                        dst = quarantine_dir.join(format!("{stem}.bak.{ts}.jsonl"));
                    }
                    std::fs::rename(&src, &dst)?;
                    moved += 1;
                }
            }
            Ok(format!(
                "quarantined {moved} corrupted session log(s) into {}",
                quarantine_dir.display()
            ))
        }
        RepairActionKind::ConfigureCredentials { .. }
        | RepairActionKind::SyncCatalogCache
        | RepairActionKind::TrustProjectConfig
        | RepairActionKind::ReloadMemory
        | RepairActionKind::InstallLinuxSandbox => Err(CliError::Config(format!(
            "repair action '{}' requires interactive or async controller handling",
            action.stable_id()
        ))),
    }
}

fn backup_corrupted_file(path: &Path) -> Result<Option<PathBuf>, CliError> {
    if !path.exists() {
        return Ok(None);
    }
    let ts = epoch_secs();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("backup");
    let backup_path = path.with_file_name(format!("{name}.bak.{ts}"));
    std::fs::rename(path, &backup_path)?;
    Ok(Some(backup_path))
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
