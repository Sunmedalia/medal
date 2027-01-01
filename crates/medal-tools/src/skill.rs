//! `load_skill` 工具与共享只读 [`SkillStore`]：按需加载已发现 Agent Skill 的完整指令与附带资源清单。

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use medal_core::{ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{is_likely_binary, map_sandbox_err};

/// 单次 `load_skill` 读取 `SKILL.md` 的最大字节上限（64 KiB）。
const MAX_SKILL_READ_BYTES: usize = 64 * 1024;

/// 提供给 `load_skill` 工具查询的轻量 Skill 只读元数据条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRecord {
    /// 规范小写 Skill 名称（如 `"pdf-processing"`）。
    pub name: String,
    /// 来源作用域标签（如 `"user:medal"`、`"project:claude"`）。
    pub scope_label: String,
    /// 简短描述。
    pub description: String,
    /// Skill 规范化目录路径。
    pub dir: PathBuf,
    /// `SKILL.md` 规范化路径。
    pub skill_md_path: PathBuf,
    /// Skill 目录内附带的辅助文件相对路径列表。
    pub bundled_files: Vec<String>,
    /// 是否禁止模型通过 `load_skill` 加载。
    pub disable_model_invocation: bool,
    /// 可选内置嵌入 `SKILL.md` 原始内容（存在时直接按需解析，无需访问磁盘）。
    pub inline_content: Option<String>,
}

/// 线程安全的会话级 Skill 目录共享存储（支持 `/skills reload` 与配置热重载无感刷新）。
#[derive(Debug, Default)]
pub struct SkillStore {
    records: RwLock<Vec<SkillRecord>>,
}

impl SkillStore {
    /// 构造空的 Skill 存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用初始 Skill 清单构造存储。
    pub fn with_records(records: Vec<SkillRecord>) -> Self {
        Self {
            records: RwLock::new(records),
        }
    }

    /// 原子替换当前 Skill 清单快照。
    pub fn set(&self, records: Vec<SkillRecord>) {
        if let Ok(mut guard) = self.records.write() {
            *guard = records;
        }
    }

    /// 获取全部 Skill 条目快照。
    pub fn list(&self) -> Vec<SkillRecord> {
        self.records
            .read()
            .map_or_else(|_| Vec::new(), |guard| guard.clone())
    }

    /// 按名称（大小写不敏感）查找单条 Skill 元数据。
    pub fn find(&self, name: &str) -> Option<SkillRecord> {
        let needle = name.trim();
        self.records.read().ok().and_then(|guard| {
            guard
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(needle))
                .cloned()
        })
    }

    /// 返回允许模型调用的 Skill 名称列表。
    pub fn model_visible_names(&self) -> Vec<String> {
        self.records.read().map_or_else(
            |_| Vec::new(),
            |guard| {
                guard
                    .iter()
                    .filter(|r| !r.disable_model_invocation)
                    .map(|r| r.name.clone())
                    .collect()
            },
        )
    }

    /// 判断当前是否存在至少一个允许模型调用的 Skill。
    pub fn has_model_skills(&self) -> bool {
        self.records
            .read()
            .is_ok_and(|guard| guard.iter().any(|r| !r.disable_model_invocation))
    }
}

/// Strongly-typed arguments for `load_skill`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoadSkillArgs {
    /// Exact skill name from `<available_skills>` (e.g. "pdf-processing").
    pub name: String,
}

/// 只读并发 Skill 按需加载工具（`load_skill`）。
#[derive(Debug, Clone)]
pub struct LoadSkillTool {
    store: Arc<SkillStore>,
}

impl LoadSkillTool {
    /// 使用共享 [`SkillStore`] 构造 `load_skill` 工具。
    pub const fn new(store: Arc<SkillStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TypedTool for LoadSkillTool {
    type Args = LoadSkillArgs;

    fn name(&self) -> &'static str {
        "load_skill"
    }

    fn description(&self) -> &'static str {
        "Load the full instructions of an available Agent Skill by name (from <available_skills>), along with its directory path and bundled supporting files."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::ReadOnlyParallel
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::FsRead
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let requested = args.name.trim();
        if requested.is_empty() {
            return Err(ToolError::InvalidInput {
                message: "skill name must not be empty".to_owned(),
            });
        }

        let Some(record) = self.store.find(requested) else {
            let available = self.store.model_visible_names();
            let hint = if available.is_empty() {
                "no skills are currently loaded".to_owned()
            } else {
                format!("available skills: {}", available.join(", "))
            };
            return Err(ToolError::ExecutionFailed {
                message: format!("unknown skill '{requested}' ({hint})"),
            });
        };

        if record.disable_model_invocation {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "skill '{}' is configured with disable-model-invocation and can only be invoked explicitly by the user",
                    record.name
                ),
            });
        }

        let is_inline = record.inline_content.is_some();
        let (raw_text, truncated) = if let Some(inline) = record.inline_content {
            (inline, false)
        } else {
            let sandbox = Arc::clone(&ctx.sandbox);
            let skill_dir = record.dir.clone();
            let skill_path = record.skill_md_path.clone();
            let skill_name = record.name.clone();
            tokio::task::spawn_blocking(move || {
                let (opened_path, mut file) = sandbox
                    .open_file_read(&skill_path)
                    .map_err(|err| map_sandbox_err(&err))?;
                let canon_dir = std::fs::canonicalize(&skill_dir).unwrap_or(skill_dir);
                if !opened_path.starts_with(&canon_dir) {
                    return Err(ToolError::ExecutionFailed {
                        message: format!(
                            "skill '{skill_name}' SKILL.md resolved outside its skill directory"
                        ),
                    });
                }
                read_utf8_prefix(&mut file, MAX_SKILL_READ_BYTES, &opened_path)
            })
            .await
            .map_err(|err| ToolError::Internal {
                message: format!("load_skill read task panicked: {err}"),
            })??
        };

        let stripped = strip_yaml_frontmatter(&raw_text);
        let body = stripped.trim();
        if body.is_empty() {
            return Err(ToolError::ExecutionFailed {
                message: format!("skill '{}' has an empty SKILL.md body", record.name),
            });
        }

        let mut out = if is_inline {
            format!("# Skill: {} ({})\n", record.name, record.scope_label)
        } else {
            format!(
                "# Skill: {} ({})\nDirectory: {}\n",
                record.name,
                record.scope_label,
                record.dir.display()
            )
        };
        if !record.bundled_files.is_empty() {
            out.push_str("Bundled files (readable via read_file):\n");
            for rel in &record.bundled_files {
                let _ = writeln!(out, "- {}", record.dir.join(rel).display());
            }
        }
        out.push('\n');
        out.push_str(body);
        if truncated {
            out.push_str("\n\n... [SKILL.md truncated at 64 KiB limit]");
        }

        Ok(ToolOutput::text(out))
    }
}

fn read_utf8_prefix(
    file: &mut std::fs::File,
    cap: usize,
    path: &std::path::Path,
) -> Result<(String, bool), ToolError> {
    let mut bytes = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| ToolError::ExecutionFailed {
            message: format!("failed to read '{}': {err}", path.display()),
        })?;
    let truncated = bytes.len() > cap;
    bytes.truncate(cap);
    if is_likely_binary(&bytes) {
        return Err(ToolError::ExecutionFailed {
            message: format!("'{}' appears to be a binary file", path.display()),
        });
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).map_err(|utf8_err| {
                ToolError::ExecutionFailed {
                    message: format!("'{}' is not valid UTF-8: {utf8_err}", path.display()),
                }
            })?
        }
        Err(err) => {
            return Err(ToolError::ExecutionFailed {
                message: format!("'{}' is not valid UTF-8: {err}", path.display()),
            });
        }
    };
    Ok((text.to_owned(), truncated))
}

fn strip_yaml_frontmatter(raw: &str) -> String {
    let normalized = raw
        .strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .replace("\r\n", "\n");
    let Some((first_line, rest)) = normalized.split_once('\n') else {
        return normalized;
    };
    if first_line.trim_end_matches([' ', '\t']) != "---" {
        return normalized;
    }
    let mut offset = 0usize;
    while offset <= rest.len() {
        let slice = &rest[offset..];
        let (line, next_offset) = match slice.find('\n') {
            Some(idx) => (&slice[..idx], offset + idx + 1),
            None => (slice, rest.len() + 1),
        };
        let trimmed_end = line.trim_end_matches([' ', '\t']);
        if trimmed_end == "---" || trimmed_end == "..." {
            return if next_offset <= rest.len() {
                rest[next_offset..].to_owned()
            } else {
                String::new()
            };
        }
        if next_offset > rest.len() {
            break;
        }
        offset = next_offset;
    }
    normalized
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use medal_core::{
        CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProgressSender, SandboxError,
        ToolContext,
    };
    use medal_protocol::{SessionId, ToolCallId, TurnId};
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use super::*;

    struct TestReadSandbox {
        allowed_roots: Vec<PathBuf>,
    }

    #[async_trait]
    impl ExecutionSandbox for TestReadSandbox {
        fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
            let canon =
                std::fs::canonicalize(path).map_err(|err| SandboxError::PathResolutionFailed {
                    path: path.to_path_buf(),
                    message: err.to_string(),
                })?;
            if access == PathAccess::Read && self.allowed_roots.iter().any(|r| canon.starts_with(r))
            {
                Ok(canon)
            } else {
                Err(SandboxError::PathOutsideWorkspace {
                    path: canon,
                    workspace_root: self.allowed_roots[0].clone(),
                })
            }
        }

        async fn exec(
            &self,
            _spec: CommandSpec,
            _cancel: CancellationToken,
        ) -> Result<CommandOutput, SandboxError> {
            Err(SandboxError::ExecutionFailed {
                message: "unused".to_owned(),
            })
        }
    }

    fn make_ctx(ws: &Path, extra_ro: Option<&Path>) -> ToolContext {
        let mut roots = vec![std::fs::canonicalize(ws).unwrap()];
        if let Some(ro) = extra_ro {
            roots.push(std::fs::canonicalize(ro).unwrap());
        }
        ToolContext {
            session_id: SessionId::new(),
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("call_skill").unwrap(),
            workspace_root: roots[0].clone(),
            sandbox: Arc::new(TestReadSandbox {
                allowed_roots: roots,
            }),
            cancel: CancellationToken::new(),
            progress: ProgressSender::noop(),
            user_question: None,
        }
    }

    #[tokio::test]
    async fn load_skill_reads_external_skill_and_strips_frontmatter() {
        let ws = tempdir().unwrap();
        let ext = tempdir().unwrap();
        let skill_dir = ext.path().join("demo");
        std::fs::create_dir_all(skill_dir.join("references")).unwrap();
        let md_path = skill_dir.join("SKILL.md");
        std::fs::write(
            &md_path,
            "---\nname: demo\ndescription: Demo skill\n---\n# Follow Steps\n1. Inspect code.\n2. Run tests.",
        )
        .unwrap();
        std::fs::write(skill_dir.join("references/checklist.md"), "check").unwrap();

        let store = Arc::new(SkillStore::with_records(vec![
            SkillRecord {
                name: "demo".to_owned(),
                scope_label: "user:medal".to_owned(),
                description: "Demo skill".to_owned(),
                dir: std::fs::canonicalize(&skill_dir).unwrap(),
                skill_md_path: std::fs::canonicalize(&md_path).unwrap(),
                bundled_files: vec!["references/checklist.md".to_owned()],
                disable_model_invocation: false,
                inline_content: None,
            },
            SkillRecord {
                name: "manual".to_owned(),
                scope_label: "project:medal".to_owned(),
                description: "Manual only".to_owned(),
                dir: std::fs::canonicalize(&skill_dir).unwrap(),
                skill_md_path: std::fs::canonicalize(&md_path).unwrap(),
                bundled_files: Vec::new(),
                disable_model_invocation: true,
                inline_content: None,
            },
        ]));

        let tool = LoadSkillTool::new(store);
        assert_eq!(tool.capability(), CapabilityKind::FsRead);
        assert_eq!(tool.concurrency(), ConcurrencySafety::ReadOnlyParallel);

        let output = tool
            .execute_typed(
                make_ctx(ws.path(), Some(&skill_dir)),
                LoadSkillArgs {
                    name: "DEMO".to_owned(),
                },
            )
            .await
            .unwrap();
        let text: String = output
            .content
            .iter()
            .filter_map(|b| match b {
                medal_protocol::ToolOutputBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("# Skill: demo (user:medal)"));
        assert!(text.contains("Bundled files (readable via read_file):"));
        assert!(text.contains("references/checklist.md"));
        assert!(text.contains("# Follow Steps"));
        assert!(!text.contains("description: Demo skill"));

        // Manual-only skill must be rejected for model invocation.
        let manual_err = tool
            .execute_typed(
                make_ctx(ws.path(), Some(&skill_dir)),
                LoadSkillArgs {
                    name: "manual".to_owned(),
                },
            )
            .await
            .unwrap_err();
        assert!(manual_err.to_string().contains("disable-model-invocation"));

        // Unknown skill lists available model-visible skills.
        let unknown_err = tool
            .execute_typed(
                make_ctx(ws.path(), Some(&skill_dir)),
                LoadSkillArgs {
                    name: "missing".to_owned(),
                },
            )
            .await
            .unwrap_err();
        let msg = unknown_err.to_string();
        assert!(msg.contains("unknown skill 'missing'"));
        assert!(msg.contains("demo"));
        assert!(!msg.contains("manual"));
    }

    #[test]
    fn strip_yaml_frontmatter_handles_bom_trailing_spaces_and_empty_block() {
        assert_eq!(
            strip_yaml_frontmatter("\u{feff}---  \nname: demo\n--- \nBody\n---\nMore"),
            "Body\n---\nMore"
        );
        assert_eq!(
            strip_yaml_frontmatter("---\n---\n# Title\n---\nFooter"),
            "# Title\n---\nFooter"
        );
    }

    #[tokio::test]
    async fn load_skill_respects_cancellation_and_rejects_symlink_escape_to_workspace_file() {
        let ws = tempdir().unwrap();
        let skill_dir = ws.path().join(".medal/skills/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let other_file = ws.path().join("secret.txt");
        std::fs::write(&other_file, "workspace secret").unwrap();
        let md_path = skill_dir.join("SKILL.md");
        std::fs::write(&md_path, "safe body").unwrap();

        let store = Arc::new(SkillStore::with_records(vec![SkillRecord {
            name: "demo".to_owned(),
            scope_label: "project:medal".to_owned(),
            description: "demo".to_owned(),
            dir: std::fs::canonicalize(&skill_dir).unwrap(),
            skill_md_path: std::fs::canonicalize(&md_path).unwrap(),
            bundled_files: Vec::new(),
            disable_model_invocation: false,
            inline_content: None,
        }]));
        let tool = LoadSkillTool::new(store);

        let cancelled_ctx = make_ctx(ws.path(), None);
        cancelled_ctx.cancel.cancel();
        let cancel_err = tool
            .execute_typed(
                cancelled_ctx,
                LoadSkillArgs {
                    name: "demo".to_owned(),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(cancel_err, ToolError::Cancelled));

        #[cfg(unix)]
        {
            std::fs::remove_file(&md_path).unwrap();
            std::os::unix::fs::symlink(&other_file, &md_path).unwrap();
            let swap_err = tool
                .execute_typed(
                    make_ctx(ws.path(), None),
                    LoadSkillArgs {
                        name: "demo".to_owned(),
                    },
                )
                .await
                .unwrap_err();
            assert!(
                swap_err
                    .to_string()
                    .contains("resolved outside its skill directory")
            );
        }
    }

    #[tokio::test]
    async fn load_skill_loads_inline_builtin_skill() {
        let ws = tempdir().unwrap();
        let store = Arc::new(SkillStore::with_records(vec![SkillRecord {
            name: "medal-guide".to_owned(),
            scope_label: "builtin".to_owned(),
            description: "Medal built-in guide".to_owned(),
            dir: PathBuf::new(),
            skill_md_path: PathBuf::new(),
            bundled_files: Vec::new(),
            disable_model_invocation: false,
            inline_content: Some(
                "---\nname: medal-guide\ndescription: Medal built-in guide\n---\n# Guide\nRun `medal approver schema`."
                    .to_owned(),
            ),
        }]));
        let tool = LoadSkillTool::new(store);
        let output = tool
            .execute_typed(
                make_ctx(ws.path(), None),
                LoadSkillArgs {
                    name: "medal-guide".to_owned(),
                },
            )
            .await
            .unwrap();
        let text: String = output
            .content
            .iter()
            .filter_map(|b| match b {
                medal_protocol::ToolOutputBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("# Skill: medal-guide (builtin)\n\n# Guide"));
        assert!(!text.contains("Directory:"));
        assert!(text.contains("medal approver schema"));
    }
}
