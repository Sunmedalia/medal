//! 跨生态 Agent Skills 发现、Frontmatter 解析、渐进式目录组装与调用计划。
//!
//! # 发现路径与优先级（低 → 高，同名覆盖）
//! - 用户级：`~/.agents/skills/*/SKILL.md` < `~/.claude/skills/*/SKILL.md` < `<medal_home>/skills/*/SKILL.md`
//! - 项目级（从 Git 仓库根逐级向下至当前工作区）：
//!   `.agents/skills/*/SKILL.md` < `.claude/skills/*/SKILL.md` < `.medal/skills/*/SKILL.md`
//!
//! # 安全约束
//! - 用户级允许符号链接目录（兼容常见包管理器安装的软链接），并按规范化 `SKILL.md` 路径去重；
//! - 项目级严格校验目录与 `SKILL.md` 规范化落点不得逃逸出 Git 根/工作区边界；
//! - 项目级 Skill 的 `mode`/`effort`/`model` 与正文 `@file` 展开受 `--trust-project-config` 约束。

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use medal_core::{HeuristicTokenEstimator, TokenEstimator};
use medal_protocol::{PolicyMode, ThinkingConfig};

use crate::custom::{CommandPlan, expand_command_template};
use crate::error::AppError;
use crate::memory::{find_git_root, project_search_dirs, read_text_prefix};

/// 单个 `SKILL.md` 文件允许读取的最大字节上限（64 KiB）。
pub const MAX_SKILL_FILE_BYTES: usize = 64 * 1024;
/// 注入系统提示词的 `<available_skills>` 目录总字节上限（16 KiB）。
pub const MAX_SKILLS_CATALOG_BYTES: usize = 16 * 1024;
/// 单次会话最多保留的 Skill 数量上限。
pub const MAX_DISCOVERED_SKILLS: usize = 128;

const MAX_SKILL_NAME_LEN: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 240;
const MAX_BUNDLED_FILES: usize = 64;
const MAX_BUNDLED_DEPTH: usize = 3;

/// Skill 的发现作用域来源（按枚举声明顺序优先级递增）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillScope {
    /// Medal 内置嵌入的 Skill（最低优先级，可被任意用户级/项目级同名 Skill 覆盖）。
    Builtin,
    /// 用户级 `~/.agents/skills/`。
    UserAgents,
    /// 用户级 `~/.claude/skills/`。
    UserClaude,
    /// 用户级 `<medal_home>/skills/`（默认 `~/.medal/skills/`）。
    UserMedal,
    /// 项目级 `<dir>/.agents/skills/`。
    ProjectAgents,
    /// 项目级 `<dir>/.claude/skills/`。
    ProjectClaude,
    /// 项目级 `<dir>/.medal/skills/`。
    ProjectMedal,
}

impl SkillScope {
    /// 返回人类可读作用域标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::UserAgents => "user:agents",
            Self::UserClaude => "user:claude",
            Self::UserMedal => "user:medal",
            Self::ProjectAgents => "project:agents",
            Self::ProjectClaude => "project:claude",
            Self::ProjectMedal => "project:medal",
        }
    }

    /// 判断该 Skill 是否来自项目工作区作用域。
    pub const fn is_project(self) -> bool {
        matches!(
            self,
            Self::ProjectAgents | Self::ProjectClaude | Self::ProjectMedal
        )
    }
}

/// `SKILL.md` 可选头部 YAML Frontmatter 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFrontmatter {
    /// 规范名称（缺省回退至父目录名）。
    pub name: Option<String>,
    /// 单行或多行描述文本。
    pub description: Option<String>,
    /// 可选参数提示（如 `"[topic]"`）。
    pub argument_hint: Option<String>,
    /// 若为 `true`，不向模型目录暴露且禁止 `load_skill` 调用，仅允许用户手动 `/<name>` 触发。
    pub disable_model_invocation: bool,
    /// 若为 `false`，不向 `/` 斜杠命令表注册，仅允许模型按需加载。
    pub user_invocable: bool,
    /// 可选开源协议声明。
    pub license: Option<String>,
    /// 可选兼容性说明。
    pub compatibility: Option<String>,
    /// 可选用户触发时的临时模型覆盖。
    pub model: Option<String>,
    /// 可选用户触发时的临时推理深度覆盖。
    pub effort: Option<String>,
    /// 可选用户触发时的临时权限模式覆盖。
    pub mode: Option<String>,
}

impl Default for SkillFrontmatter {
    fn default() -> Self {
        Self {
            name: None,
            description: None,
            argument_hint: None,
            disable_model_invocation: false,
            user_invocable: true,
            license: None,
            compatibility: None,
            model: None,
            effort: None,
            mode: None,
        }
    }
}

/// 已发现并经安全边界校验的单个 Skill 元数据条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// 规范小写名称（如 `"pdf-processing"`）。
    pub name: String,
    /// 来源作用域。
    pub scope: SkillScope,
    /// 规范化后的 Skill 所在目录路径。
    pub dir: PathBuf,
    /// 规范化后的 `SKILL.md` 物理路径。
    pub path: PathBuf,
    /// 摘要描述（用于系统提示词目录与 `/skills` 展示）。
    pub description: String,
    /// 可选参数提示。
    pub argument_hint: Option<String>,
    /// 是否禁止模型自动发现与 `load_skill` 加载。
    pub disable_model_invocation: bool,
    /// 是否允许用户通过 `/<name>` 或 `/skill:<name>` 直接触发。
    pub user_invocable: bool,
    /// 可选协议元信息。
    pub license: Option<String>,
    /// 可选环境兼容性说明。
    pub compatibility: Option<String>,
    /// 可选模型覆盖。
    pub model: Option<String>,
    /// 可选推理深度覆盖。
    pub effort: Option<String>,
    /// 可选权限模式覆盖。
    pub mode: Option<String>,
    /// `SKILL.md` 正文字节数（经上限裁剪后）。
    pub bytes: usize,
    /// 目录条目的启发式 Token 估算值。
    pub estimated_tokens: u64,
    /// `SKILL.md` 是否因超过 64 KiB 上限而被截断。
    pub truncated: bool,
    /// Skill 目录内附带的辅助文件相对路径列表（如 `references/api.md`、`scripts/run.py`）。
    pub bundled_files: Vec<String>,
    /// 被当前高优先级 Skill 覆盖的同名旧来源路径列表。
    pub shadowed_paths: Vec<PathBuf>,
    /// 若为内置嵌入 Skill，则保存完整原始 `SKILL.md` 内容（按需解析正文，不访问磁盘）。
    pub builtin_content: Option<&'static str>,
}

const BUILTIN_SKILLS_RAW: &[&str] = &[include_str!("builtin_skills/medal-guide.md")];

/// 返回随二进制嵌入的内置 Agent Skills 列表（最低作用域优先级 [`SkillScope::Builtin`]）。
pub fn builtin_skills() -> Vec<Skill> {
    let estimator = HeuristicTokenEstimator;
    let mut skills = Vec::with_capacity(BUILTIN_SKILLS_RAW.len());
    for &raw in BUILTIN_SKILLS_RAW {
        let (fm, body) = parse_skill_markdown(raw);
        let trimmed_body = body.trim();
        let Some(name) = fm.name.as_deref().and_then(normalize_skill_name) else {
            continue;
        };
        if trimmed_body.is_empty() {
            continue;
        }
        let description = fm
            .description
            .as_deref()
            .map(collapse_single_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| first_nonempty_line(trimmed_body, MAX_DESCRIPTION_CHARS));
        let description = truncate_chars(&description, MAX_DESCRIPTION_CHARS);
        let catalog_line = format!(
            "- name: {name}\n  scope: {}\n  description: {description}\n",
            SkillScope::Builtin.label()
        );
        let estimated_tokens = estimator.estimate_text(&catalog_line);
        skills.push(Skill {
            name,
            scope: SkillScope::Builtin,
            dir: PathBuf::new(),
            path: PathBuf::new(),
            description,
            argument_hint: fm.argument_hint,
            disable_model_invocation: fm.disable_model_invocation,
            user_invocable: fm.user_invocable,
            license: fm.license,
            compatibility: fm.compatibility,
            model: fm.model,
            effort: fm.effort,
            mode: fm.mode,
            bytes: trimmed_body.len(),
            estimated_tokens,
            truncated: false,
            bundled_files: Vec::new(),
            shadowed_paths: Vec::new(),
            builtin_content: Some(raw),
        });
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// 从 `medal_home` 与 `workspace_root` 按跨生态优先级自动发现全部 Skill（含内置嵌入 Skill，用户级/项目级同名覆盖）。
///
/// 当 `medal_home` 为绝对路径且目录名为 `.medal` 时，自动将其父目录视为用户主目录以扫描
/// `<home>/.agents/skills` 与 `<home>/.claude/skills`。
pub fn discover_skills(medal_home: &Path, workspace_root: &Path) -> Vec<Skill> {
    let inferred_home = (medal_home.is_absolute()
        && medal_home.file_name() == Some(OsStr::new(".medal")))
    .then(|| medal_home.parent())
    .flatten();
    let mut by_name: BTreeMap<String, Skill> = builtin_skills()
        .into_iter()
        .map(|skill| (skill.name.clone(), skill))
        .collect();
    for skill in discover_skills_with_home(inferred_home, medal_home, workspace_root) {
        by_name.insert(skill.name.clone(), skill);
    }
    let mut skills: Vec<Skill> = by_name.into_values().collect();
    if skills.len() > MAX_DISCOVERED_SKILLS {
        skills.sort_by(|a, b| b.scope.cmp(&a.scope).then_with(|| a.name.cmp(&b.name)));
        skills.truncate(MAX_DISCOVERED_SKILLS);
        skills.sort_by(|a, b| a.name.cmp(&b.name));
    }
    skills
}

/// 显式指定可选用户主目录 `home_dir`、`medal_home` 与 `workspace_root` 发现全部 Skill（便于测试隔离）。
pub fn discover_skills_with_home(
    home_dir: Option<&Path>,
    medal_home: &Path,
    workspace_root: &Path,
) -> Vec<Skill> {
    let canon_ws =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let project_boundary = find_git_root(&canon_ws)
        .and_then(|root| std::fs::canonicalize(&root).ok().or(Some(root)))
        .unwrap_or_else(|| canon_ws.clone());

    // 先收集用户级目录并规范化：若在 `$HOME`（或 `$HOME/.git` 存在）下运行，
    // 个人全局 `~/.{agents,claude,medal}/skills` 应始终保留 `User*` 语义，避免被降级为未信任项目目录。
    let mut scan_roots: Vec<(SkillScope, PathBuf)> = Vec::new();
    let mut user_canon_roots: Vec<PathBuf> = Vec::new();
    if let Some(home) = home_dir.filter(|p| p.is_absolute()) {
        for (scope, rel) in [
            (SkillScope::UserAgents, ".agents/skills"),
            (SkillScope::UserClaude, ".claude/skills"),
        ] {
            let root = home.join(rel);
            if let Ok(canon) = std::fs::canonicalize(&root)
                && !user_canon_roots.contains(&canon)
            {
                user_canon_roots.push(canon);
            }
            scan_roots.push((scope, root));
        }
    }
    if medal_home.is_absolute() {
        let user_medal_skills = medal_home.join("skills");
        if let Ok(canon) = std::fs::canonicalize(&user_medal_skills)
            && !user_canon_roots.contains(&canon)
        {
            user_canon_roots.push(canon);
        }
        scan_roots.push((SkillScope::UserMedal, user_medal_skills));
    }

    let project_dirs = project_search_dirs(workspace_root);
    for dir in &project_dirs {
        for (scope, rel) in [
            (SkillScope::ProjectAgents, ".agents/skills"),
            (SkillScope::ProjectClaude, ".claude/skills"),
            (SkillScope::ProjectMedal, ".medal/skills"),
        ] {
            let root = dir.join(rel);
            if !is_same_as_known_root(&root, &user_canon_roots) {
                scan_roots.push((scope, root));
            }
        }
    }

    // 禁止任何 Skill（含用户级软链接）解析为以下敏感/共享宿主根目录或其祖先，
    // 避免 `external_skill_roots` 将 `$HOME`、`~/.medal`、`~/.claude`、`/tmp` 等加入读白名单或锁死可写目录。
    let mut forbidden_targets: Vec<PathBuf> = Vec::new();
    let mut push_forbidden = |p: &Path| {
        if let Ok(canon) = std::fs::canonicalize(p)
            && !forbidden_targets.contains(&canon)
        {
            forbidden_targets.push(canon);
        }
    };
    push_forbidden(&canon_ws);
    push_forbidden(&std::env::temp_dir());
    if let Some(home) = home_dir.filter(|p| p.is_absolute()) {
        push_forbidden(home);
        for rel in [".agents", ".claude", ".ssh", ".aws", ".gnupg", ".kube"] {
            push_forbidden(&home.join(rel));
        }
    }
    if medal_home.is_absolute() {
        push_forbidden(medal_home);
    }
    for (_, root) in &scan_roots {
        push_forbidden(root);
        if let Some(parent) = root.parent() {
            push_forbidden(parent);
        }
    }

    let estimator = HeuristicTokenEstimator;
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();

    for (scope, root) in scan_roots {
        scan_skills_root(
            &root,
            scope,
            &canon_ws,
            &project_boundary,
            &forbidden_targets,
            estimator,
            &mut by_name,
        );
    }

    let mut skills: Vec<Skill> = by_name.into_values().collect();
    if skills.len() > MAX_DISCOVERED_SKILLS {
        let total = skills.len();
        skills.sort_by(|a, b| b.scope.cmp(&a.scope).then_with(|| a.name.cmp(&b.name)));
        skills.truncate(MAX_DISCOVERED_SKILLS);
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        tracing::warn!(
            total,
            kept = MAX_DISCOVERED_SKILLS,
            "discovered skills exceeded cap; retained highest-priority scopes"
        );
    }
    skills
}

fn is_same_as_known_root(candidate: &Path, known_canon_roots: &[PathBuf]) -> bool {
    std::fs::canonicalize(candidate)
        .is_ok_and(|canon| known_canon_roots.iter().any(|p| p == &canon))
}

fn scan_skills_root(
    root: &Path,
    scope: SkillScope,
    canon_ws: &Path,
    project_boundary: &Path,
    forbidden_targets: &[PathBuf],
    estimator: HeuristicTokenEstimator,
    by_name: &mut BTreeMap<String, Skill>,
) {
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return;
    };
    if !canon_root.is_dir() {
        return;
    }
    if scope.is_project() && !canon_root.starts_with(project_boundary) {
        tracing::warn!(
            root = %root.display(),
            resolved = %canon_root.display(),
            boundary = %project_boundary.display(),
            "skipping project skills directory escaping workspace boundary"
        );
        return;
    }

    let Ok(rd) = std::fs::read_dir(&canon_root) else {
        return;
    };
    let mut child_dirs: Vec<PathBuf> = rd
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                return None;
            }
            let path = entry.path();
            let meta = std::fs::metadata(&path).ok()?;
            meta.is_dir().then_some(path)
        })
        .collect();
    child_dirs.sort();

    for entry_dir in child_dirs {
        let Some(skill) = load_single_skill(
            &entry_dir,
            scope,
            canon_ws,
            project_boundary,
            forbidden_targets,
            estimator,
        ) else {
            continue;
        };
        if let Some(prev) = by_name.remove(&skill.name) {
            let mut merged = skill;
            let mut shadowed = prev.shadowed_paths;
            if prev.path != merged.path && !shadowed.contains(&prev.path) {
                shadowed.push(prev.path);
            }
            shadowed.retain(|p| p != &merged.path);
            merged.shadowed_paths = shadowed;
            by_name.insert(merged.name.clone(), merged);
        } else {
            by_name.insert(skill.name.clone(), skill);
        }
    }
}

fn load_single_skill(
    entry_dir: &Path,
    scope: SkillScope,
    canon_ws: &Path,
    project_boundary: &Path,
    forbidden_targets: &[PathBuf],
    estimator: HeuristicTokenEstimator,
) -> Option<Skill> {
    let canon_dir = std::fs::canonicalize(entry_dir).ok()?;
    if !canon_dir.is_dir() || canon_dir.parent().is_none() {
        return None;
    }
    // 禁止 Skill 目录解析为工作区祖先、`$HOME`、`/tmp`、`~/.medal`、`~/.claude` 等宿主敏感/共享目录或其祖先。
    if canon_ws.starts_with(&canon_dir)
        || forbidden_targets.iter().any(|f| f.starts_with(&canon_dir))
    {
        tracing::warn!(
            dir = %entry_dir.display(),
            resolved = %canon_dir.display(),
            workspace = %canon_ws.display(),
            "skipping skill directory targeting or enclosing workspace/host root"
        );
        return None;
    }
    if scope.is_project() {
        let dot_git = project_boundary.join(".git");
        let inside_git = canon_dir == dot_git
            || canon_dir.starts_with(&dot_git)
            || canon_dir
                .components()
                .any(|c| c.as_os_str() == OsStr::new(".git"));
        if !canon_dir.starts_with(project_boundary) || canon_dir == project_boundary || inside_git {
            tracing::warn!(
                dir = %entry_dir.display(),
                resolved = %canon_dir.display(),
                "skipping project skill directory escaping or targeting repository root/.git"
            );
            return None;
        }
    }

    let skill_md = canon_dir.join("SKILL.md");
    let canon_md = std::fs::canonicalize(&skill_md).ok()?;
    if !canon_md.is_file() {
        return None;
    }
    if !canon_md.starts_with(&canon_dir) {
        tracing::warn!(
            path = %skill_md.display(),
            resolved = %canon_md.display(),
            "skipping SKILL.md symlink escaping its skill directory"
        );
        return None;
    }
    if scope.is_project() && !canon_md.starts_with(project_boundary) {
        return None;
    }

    let (raw, truncated) = read_text_prefix(&canon_md, MAX_SKILL_FILE_BYTES).ok()?;
    let (fm, body) = parse_skill_markdown(&raw);
    let trimmed_body = body.trim();
    if trimmed_body.is_empty() {
        return None;
    }

    let fallback_name = entry_dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let raw_name = fm
        .name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&fallback_name);
    let name = normalize_skill_name(raw_name)?;

    let description = fm
        .description
        .as_deref()
        .map(collapse_single_line)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| first_nonempty_line(trimmed_body, MAX_DESCRIPTION_CHARS));
    let description = truncate_chars(&description, MAX_DESCRIPTION_CHARS);

    let bundled_files = collect_bundled_files(&canon_dir);
    let catalog_line = format!(
        "- name: {name}\n  scope: {}\n  description: {description}\n",
        scope.label()
    );
    let estimated_tokens = estimator.estimate_text(&catalog_line);

    Some(Skill {
        name,
        scope,
        dir: canon_dir,
        path: canon_md,
        description,
        argument_hint: fm.argument_hint,
        disable_model_invocation: fm.disable_model_invocation,
        user_invocable: fm.user_invocable,
        license: fm.license,
        compatibility: fm.compatibility,
        model: fm.model,
        effort: fm.effort,
        mode: fm.mode,
        bytes: trimmed_body.len(),
        estimated_tokens,
        truncated,
        bundled_files,
        shadowed_paths: Vec::new(),
        builtin_content: None,
    })
}

/// 校验并规范化 Skill 名称（小写、长度 `1..=64`、仅含 ASCII 字母/数字/`-`/`_`/`:`）。
pub fn normalize_skill_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > MAX_SKILL_NAME_LEN {
        return None;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
    {
        Some(trimmed)
    } else {
        None
    }
}

/// 零依赖解析 `SKILL.md` 的可选 YAML Frontmatter（支持单行标量、引号标量、行内注释与 `|`/`>` 多行块标量）及正文。
pub fn parse_skill_markdown(raw: &str) -> (SkillFrontmatter, String) {
    let normalized = raw
        .strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .replace("\r\n", "\n");
    let Some((header, body)) = split_yaml_frontmatter(&normalized) else {
        return (SkillFrontmatter::default(), normalized);
    };

    let fm = parse_frontmatter_lines(header);
    (fm, body.to_owned())
}

fn split_yaml_frontmatter(normalized: &str) -> Option<(&str, &str)> {
    let (first_line, rest) = normalized.split_once('\n')?;
    if first_line.trim_end_matches([' ', '\t']) != "---" {
        return None;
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
            let header = rest[..offset].strip_suffix('\n').unwrap_or(&rest[..offset]);
            let body = if next_offset <= rest.len() {
                &rest[next_offset..]
            } else {
                ""
            };
            return Some((header, body));
        }
        if next_offset > rest.len() {
            break;
        }
        offset = next_offset;
    }
    None
}

fn parse_frontmatter_lines(header: &str) -> SkillFrontmatter {
    let mut fm = SkillFrontmatter::default();
    let lines: Vec<&str> = header.lines().collect();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || line.starts_with(' ')
            || line.starts_with('\t')
        {
            idx += 1;
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            idx += 1;
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let raw_val = v.trim();
        idx += 1;

        let val = if is_block_scalar_indicator(raw_val) {
            let folded = raw_val.starts_with('>');
            let mut block_lines = Vec::new();
            while idx < lines.len() {
                let next = lines[idx];
                if next.starts_with(' ') || next.starts_with('\t') || next.trim().is_empty() {
                    block_lines.push(next.trim());
                    idx += 1;
                } else {
                    break;
                }
            }
            if folded {
                block_lines
                    .into_iter()
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                block_lines.join("\n").trim().to_owned()
            }
        } else {
            unquote_yaml_scalar(raw_val)
        };

        if val.is_empty() {
            continue;
        }
        apply_frontmatter_field(&mut fm, &key, val);
    }

    fm
}

fn apply_frontmatter_field(fm: &mut SkillFrontmatter, key: &str, val: String) {
    match key {
        "name" => fm.name = Some(val),
        "description" => fm.description = Some(val),
        "argument-hint" | "argument_hint" => fm.argument_hint = Some(val),
        "disable-model-invocation" | "disable_model_invocation" => {
            if let Some(flag) = parse_yaml_bool(&val) {
                fm.disable_model_invocation = flag;
            }
        }
        "user-invocable" | "user_invocable" => {
            if let Some(flag) = parse_yaml_bool(&val) {
                fm.user_invocable = flag;
            }
        }
        "license" => fm.license = Some(val),
        "compatibility" => fm.compatibility = Some(val),
        "model" => fm.model = Some(val),
        "effort" => fm.effort = Some(val),
        "mode" | "permission-mode" | "permission_mode" => fm.mode = Some(val),
        _ => {}
    }
}

fn parse_yaml_bool(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn is_block_scalar_indicator(raw: &str) -> bool {
    let head = strip_unquoted_yaml_comment(raw);
    matches!(head, "|" | "|-" | "|+" | ">" | ">-" | ">+")
}

fn strip_unquoted_yaml_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'#' && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) {
            return s[..idx].trim_end();
        }
    }
    s.trim_end()
}

fn unquote_yaml_scalar(s: &str) -> String {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix('"')
        && let Some((content, trailing)) = parse_double_quoted_yaml(rest)
    {
        let trailing = trailing.trim();
        if trailing.is_empty() || trailing.starts_with('#') {
            return content.trim().to_owned();
        }
    }
    if let Some(rest) = trimmed.strip_prefix('\'')
        && let Some((content, trailing)) = parse_single_quoted_yaml(rest)
    {
        let trailing = trailing.trim();
        if trailing.is_empty() || trailing.starts_with('#') {
            return content.trim().to_owned();
        }
    }
    strip_unquoted_yaml_comment(trimmed).trim().to_owned()
}

fn parse_double_quoted_yaml(s: &str) -> Option<(String, &str)> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            let (_, next) = chars.next()?;
            match next {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }
        if ch == '"' {
            return Some((out, &s[idx + 1..]));
        }
        out.push(ch);
    }
    None
}

fn parse_single_quoted_yaml(s: &str) -> Option<(String, &str)> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\'' {
            if let Some(&(_, '\'')) = chars.peek() {
                chars.next();
                out.push('\'');
                continue;
            }
            return Some((out, &s[idx + 1..]));
        }
        out.push(ch);
    }
    None
}

fn collapse_single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_nonempty_line(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or("Skill instructions");
    truncate_chars(line, max_chars)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn collect_bundled_files(skill_dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    collect_bundled_files_inner(skill_dir, skill_dir, 0, &mut files);
    files.sort();
    files
}

fn collect_bundled_files_inner(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth >= MAX_BUNDLED_DEPTH || out.len() >= MAX_BUNDLED_FILES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();

    for path in entries {
        if out.len() >= MAX_BUNDLED_FILES {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if depth == 0 && name == "SKILL.md" {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let Ok(canon) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !canon.starts_with(root) {
                continue;
            }
            if canon.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
            continue;
        }
        if meta.is_dir() {
            collect_bundled_files_inner(root, &path, depth + 1, out);
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// 生成供系统提示词尾部拼接的 `<available_skills>` 确定性元数据目录（仅含模型可见 Skill）。
///
/// 按作用域优先级（项目级优先于用户级）与名称字典序稳定排列，确保 16 KiB 预算优先保留高优先级项目 Skill；
/// 若无模型可见 Skill 则返回空字符串，避免产生额外 Token。
pub fn format_skills_catalog(skills: &[Skill]) -> String {
    let mut visible: Vec<&Skill> = skills
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .collect();
    if visible.is_empty() {
        return String::new();
    }
    visible.sort_by(|a, b| b.scope.cmp(&a.scope).then_with(|| a.name.cmp(&b.name)));

    let header = "<available_skills>\n\
When a task matches one of the skills below, call `load_skill` with the skill `name` to read its full instructions before proceeding.\n";
    let footer = "</available_skills>";
    let mut out = String::from(header);
    let mut omitted = 0usize;

    for (idx, skill) in visible.iter().enumerate() {
        let mut entry = String::new();
        let _ = writeln!(entry, "- name: {}", skill.name);
        let _ = writeln!(entry, "  scope: {}", skill.scope.label());
        let _ = writeln!(entry, "  description: {}", skill.description);
        let reserve = footer.len() + 96;
        if out
            .len()
            .saturating_add(entry.len())
            .saturating_add(reserve)
            > MAX_SKILLS_CATALOG_BYTES
        {
            omitted = visible.len().saturating_sub(idx);
            break;
        }
        out.push_str(&entry);
    }

    if omitted > 0 {
        let _ = writeln!(
            out,
            "... ({omitted} additional skill(s) omitted due to catalog size limit; run /skills to view all)"
        );
    }
    out.push_str(footer);
    out
}

/// 从磁盘（或内置嵌入内容）按需读取并剥离 Frontmatter 后的 `SKILL.md` 正文（复核物理落点不越出 Skill 目录）。
pub fn read_skill_body(skill: &Skill) -> Result<(String, bool), AppError> {
    if let Some(raw) = skill.builtin_content {
        let (_, body) = parse_skill_markdown(raw);
        return Ok((body.trim().to_owned(), false));
    }
    let canon_dir = std::fs::canonicalize(&skill.dir)?;
    let canon_md = std::fs::canonicalize(&skill.path)?;
    if !canon_md.is_file() || !canon_md.starts_with(&canon_dir) {
        return Err(AppError::Config(format!(
            "skill '{}' SKILL.md escapes its skill directory '{}'",
            skill.name,
            canon_dir.display()
        )));
    }
    let (raw, truncated) = read_text_prefix(&canon_md, MAX_SKILL_FILE_BYTES)?;
    let (_, body) = parse_skill_markdown(&raw);
    Ok((body.trim().to_owned(), truncated))
}

/// 规划用户显式调用 `/<skill-name> [args]` 或 `/skill:<name> [args]` 的提示词与临时覆盖。
///
/// 未信任的项目级 Skill 会被剥离 `mode`/`effort`/`model` 覆盖，并禁止对正文自动展开 `@file`。
pub fn plan_skill_invocation(
    skill: &Skill,
    args: &str,
    trust_project: bool,
    policy_mode: PolicyMode,
    thinking: &ThinkingConfig,
    expand: impl FnOnce(&str) -> String,
) -> Result<CommandPlan, AppError> {
    let mut notices = Vec::new();
    let mut temp_mode: Option<PolicyMode> = None;
    let mut temp_thinking: Option<ThinkingConfig> = None;
    let trusted = !skill.scope.is_project() || trust_project;

    if let Some(raw_mode) = &skill.mode {
        if trusted {
            let parsed = crate::settings::parse_policy_mode(raw_mode)?;
            if parsed != policy_mode {
                temp_mode = Some(parsed);
            }
        } else {
            notices.push(format!(
                "ignoring mode '{raw_mode}' in untrusted project skill '{}' (pass --trust-project-config to enable)",
                skill.name
            ));
        }
    }

    if let Some(raw_effort) = &skill.effort {
        if trusted {
            let parsed = crate::settings::parse_thinking_spec(raw_effort)?;
            if &parsed != thinking || skill.model.is_some() {
                temp_thinking = Some(parsed);
            }
        } else {
            notices.push(format!(
                "ignoring effort '{raw_effort}' in untrusted project skill '{}' (pass --trust-project-config to enable)",
                skill.name
            ));
        }
    }

    if let Some(raw_model) = &skill.model
        && !trusted
    {
        notices.push(format!(
            "ignoring model override '{raw_model}' in untrusted project skill '{}'",
            skill.name
        ));
    }

    let (body, truncated) = read_skill_body(skill)?;
    if body.is_empty() {
        return Err(AppError::Parse(format!(
            "skill '{}' has an empty SKILL.md body",
            skill.name
        )));
    }
    let mut expanded_body = expand_command_template(&body, args);
    let expanded = expand(if trusted { &expanded_body } else { args });
    if trusted {
        expanded_body = expanded;
    } else if let Some(appendix) = expanded.strip_prefix(args.trim_end()) {
        expanded_body.push_str(appendix);
    }

    let mut prompt = if skill.builtin_content.is_some() {
        format!(
            "<skill name=\"{}\" scope=\"{}\">\n",
            skill.name,
            skill.scope.label()
        )
    } else {
        format!(
            "<skill name=\"{}\" scope=\"{}\" dir=\"{}\">\n",
            skill.name,
            skill.scope.label(),
            skill.dir.display()
        )
    };
    if !skill.bundled_files.is_empty() {
        prompt.push_str("Bundled files (readable via read_file):\n");
        for rel in &skill.bundled_files {
            let _ = writeln!(prompt, "- {}", skill.dir.join(rel).display());
        }
        prompt.push('\n');
    }
    prompt.push_str(&expanded_body);
    if truncated {
        prompt.push_str("\n... [SKILL.md truncated due to 64 KiB size limit]");
    }
    prompt.push_str("\n</skill>");

    Ok(CommandPlan {
        prompt,
        notices,
        mode: temp_mode,
        thinking: temp_thinking,
        model: skill.model.clone().filter(|_| trusted),
    })
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn write_skill(root: &Path, dir_name: &str, content: &str) -> PathBuf {
        let dir = root.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        let md = dir.join("SKILL.md");
        std::fs::write(&md, content).unwrap();
        dir
    }

    #[test]
    fn discovers_cross_ecosystem_skills_with_precedence_and_shadowing() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let medal_home = home.join(".medal");
        let repo = tmp.path().join("repo");
        let sub = repo.join("crates/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        write_skill(
            &home.join(".agents/skills"),
            "shared",
            "---\nname: shared\ndescription: from user agents\n---\nBody A",
        );
        write_skill(
            &home.join(".claude/skills"),
            "claude-only",
            "---\ndescription: |\n  Multi-line description\n  from user claude\nlicense: MIT\n---\nBody B",
        );
        write_skill(
            &medal_home.join("skills"),
            "shared",
            "---\nname: shared\ndescription: from user medal\n---\nBody C",
        );
        let proj_dir = write_skill(
            &sub.join(".medal/skills"),
            "shared",
            "---\nname: shared\ndescription: from project medal\nmode: plan\n---\nBody D $ARGUMENTS",
        );
        std::fs::create_dir_all(proj_dir.join("references")).unwrap();
        std::fs::write(proj_dir.join("references/guide.md"), "ref").unwrap();

        let skills = discover_skills_with_home(Some(&home), &medal_home, &sub);
        assert_eq!(skills.len(), 2);

        let claude = skills.iter().find(|s| s.name == "claude-only").unwrap();
        assert_eq!(claude.scope, SkillScope::UserClaude);
        assert_eq!(
            claude.description,
            "Multi-line description from user claude"
        );
        assert_eq!(claude.license.as_deref(), Some("MIT"));

        let shared = skills.iter().find(|s| s.name == "shared").unwrap();
        assert_eq!(shared.scope, SkillScope::ProjectMedal);
        assert_eq!(shared.description, "from project medal");
        assert_eq!(shared.shadowed_paths.len(), 2);
        assert_eq!(shared.bundled_files, vec!["references/guide.md".to_owned()]);

        let catalog = format_skills_catalog(&skills);
        assert!(catalog.contains("<available_skills>"));
        assert!(catalog.contains("- name: shared"));
        assert!(catalog.contains("- name: claude-only"));
        assert!(catalog.contains("load_skill"));
    }

    #[cfg(unix)]
    #[test]
    fn follows_user_symlinks_with_dedup_and_blocks_project_escape_symlinks() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let medal_home = home.join(".medal");
        let store = tmp.path().join("skill_store/my-skill");
        let repo = tmp.path().join("repo");
        let secret = tmp.path().join("outside_secret");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&secret).unwrap();

        std::fs::write(
            store.join("SKILL.md"),
            "---\nname: linked-skill\ndescription: installed via symlink\n---\nInstructions",
        )
        .unwrap();
        std::fs::write(
            secret.join("SKILL.md"),
            "---\nname: escape-skill\ndescription: should be rejected\n---\nSecret",
        )
        .unwrap();

        // User-level symlinks in both ~/.agents/skills and ~/.claude/skills pointing to same target.
        std::fs::create_dir_all(home.join(".agents/skills")).unwrap();
        std::fs::create_dir_all(home.join(".claude/skills")).unwrap();
        std::os::unix::fs::symlink(&store, home.join(".agents/skills/linked-skill")).unwrap();
        std::os::unix::fs::symlink(&store, home.join(".claude/skills/linked-skill")).unwrap();

        // Project-level symlink escaping outside repo boundary MUST be rejected.
        std::fs::create_dir_all(repo.join(".medal/skills")).unwrap();
        std::os::unix::fs::symlink(&secret, repo.join(".medal/skills/escape-skill")).unwrap();

        let skills = discover_skills_with_home(Some(&home), &medal_home, &repo);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "linked-skill");
        assert_eq!(skills[0].scope, SkillScope::UserClaude);
        // Same canonical SKILL.md should not record itself as shadowed.
        assert_eq!(skills[0].shadowed_paths, Vec::<PathBuf>::new());
    }

    #[test]
    fn parses_visibility_flags_and_enforces_untrusted_project_skill_guards() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let medal_home = home.join(".medal");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        write_skill(
            &repo.join(".medal/skills"),
            "manual-only",
            "---\ndescription: >\n  Folded summary\n  line two\ndisable-model-invocation: true\nmode: bypass-approvals\neffort: max\nmodel: claude-opus-5-6\n---\nRun checklist for $1",
        );

        let skills = discover_skills_with_home(Some(&home), &medal_home, &repo);
        assert_eq!(skills.len(), 1);
        let s = &skills[0];
        assert!(s.disable_model_invocation);
        assert!(s.user_invocable);
        assert_eq!(s.description, "Folded summary line two");
        assert_eq!(format_skills_catalog(&skills), "");

        let untrusted = plan_skill_invocation(
            s,
            "auth",
            false,
            PolicyMode::Standard,
            &ThinkingConfig::disabled(),
            str::to_owned,
        )
        .unwrap();
        assert!(untrusted.mode.is_none());
        assert!(untrusted.thinking.is_none());
        assert!(untrusted.model.is_none());
        assert_eq!(untrusted.notices.len(), 3);
        assert!(untrusted.prompt.contains("Run checklist for auth"));

        let trusted = plan_skill_invocation(
            s,
            "auth",
            true,
            PolicyMode::Standard,
            &ThinkingConfig::disabled(),
            str::to_owned,
        )
        .unwrap();
        assert_eq!(trusted.mode, Some(PolicyMode::BypassApprovals));
        assert!(trusted.thinking.is_some());
        assert_eq!(trusted.model.as_deref(), Some("claude-opus-5-6"));
        assert_eq!(trusted.notices, Vec::<String>::new());
    }

    #[test]
    fn parses_frontmatter_with_bom_trailing_spaces_empty_block_and_inline_comments() {
        let bom_raw = "\u{feff}---   \nname: bom-skill # comment\ndescription: \"Keep # inside quotes\"\ndisable-model-invocation: true # manual only\nuser-invocable: false # internal\n---  \n# Body\n---\nSection 2";
        let (fm, body) = parse_skill_markdown(bom_raw);
        assert_eq!(fm.name.as_deref(), Some("bom-skill"));
        assert_eq!(fm.description.as_deref(), Some("Keep # inside quotes"));
        assert!(fm.disable_model_invocation);
        assert!(!fm.user_invocable);
        assert_eq!(body, "# Body\n---\nSection 2");

        // Empty frontmatter must not swallow body content before a horizontal rule.
        let empty_fm = "---\n---\n# Title\n---\nFooter";
        let (fm2, body2) = parse_skill_markdown(empty_fm);
        assert_eq!(fm2, SkillFrontmatter::default());
        assert_eq!(body2, "# Title\n---\nFooter");

        // Single-quoted YAML scalar with escaped '' and trailing comment,
        // and double-quoted scalar with escaped \" and \\.
        let sq_raw = "---\ndescription: 'Don''t skip # checks' # trailing\ncompatibility: \"Requires \\\"git\\\" \\\\ ssh\"\n---\nBody";
        let (fm3, _) = parse_skill_markdown(sq_raw);
        assert_eq!(fm3.description.as_deref(), Some("Don't skip # checks"));
        assert_eq!(
            fm3.compatibility.as_deref(),
            Some("Requires \"git\" \\ ssh")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_user_symlinks_to_host_roots_and_preserves_user_scope_inside_home_workspace() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let medal_home = home.join(".medal");
        let fake_claude = home.join(".claude");
        let ext_ws = tmp.path().join("repo");
        std::fs::create_dir_all(home.join(".agents/skills")).unwrap();
        std::fs::create_dir_all(medal_home.join("skills")).unwrap();
        std::fs::create_dir_all(&fake_claude).unwrap();
        std::fs::create_dir_all(&ext_ws).unwrap();

        // Plant SKILL.md directly in $HOME, ~/.medal, ~/.claude to simulate symlink abuse.
        std::fs::write(home.join("SKILL.md"), "home body").unwrap();
        std::fs::write(medal_home.join("SKILL.md"), "medal body").unwrap();
        std::fs::write(fake_claude.join("SKILL.md"), "claude body").unwrap();
        std::os::unix::fs::symlink(&home, home.join(".agents/skills/link-home")).unwrap();
        std::os::unix::fs::symlink(&medal_home, home.join(".agents/skills/link-medal")).unwrap();
        std::os::unix::fs::symlink(&fake_claude, home.join(".agents/skills/link-claude")).unwrap();

        let valid = write_skill(
            &medal_home.join("skills"),
            "personal",
            "---\ndescription: personal skill\nmode: plan\n---\nPersonal body",
        );

        let skills = discover_skills_with_home(Some(&home), &medal_home, &ext_ws);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "personal");

        // Running directly in `$HOME` (even with `$HOME/.git`) must keep personal skills as `UserMedal`.
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let skills_in_home = discover_skills_with_home(Some(&home), &medal_home, &home);
        assert_eq!(skills_in_home.len(), 1);
        assert_eq!(skills_in_home[0].scope, SkillScope::UserMedal);
        assert_eq!(
            skills_in_home[0].dir,
            std::fs::canonicalize(&valid).unwrap()
        );

        // Circular symlink shadowing across tiers must not keep the active path in `shadowed_paths`.
        let store_a = tmp.path().join("store_a");
        let store_b = tmp.path().join("store_b");
        std::fs::create_dir_all(&store_a).unwrap();
        std::fs::create_dir_all(&store_b).unwrap();
        std::fs::write(store_a.join("SKILL.md"), "---\nname: loop\n---\nA").unwrap();
        std::fs::write(store_b.join("SKILL.md"), "---\nname: loop\n---\nB").unwrap();
        std::fs::create_dir_all(fake_claude.join("skills")).unwrap();
        std::os::unix::fs::symlink(&store_a, home.join(".agents/skills/loop")).unwrap();
        std::os::unix::fs::symlink(&store_b, fake_claude.join("skills/loop")).unwrap();
        std::os::unix::fs::symlink(&store_a, medal_home.join("skills/loop")).unwrap();

        let looped = discover_skills_with_home(Some(&home), &medal_home, &ext_ws);
        let loop_skill = looped.iter().find(|s| s.name == "loop").unwrap();
        assert_eq!(loop_skill.scope, SkillScope::UserMedal);
        assert!(!loop_skill.shadowed_paths.contains(&loop_skill.path));
        assert_eq!(loop_skill.shadowed_paths.len(), 1);
    }

    #[test]
    fn catalog_budget_prioritizes_project_skills_over_lower_priority_user_skills() {
        let mut skills = Vec::new();
        let long_desc = "x".repeat(220);
        for idx in 0..90 {
            skills.push(Skill {
                name: format!("a-user-{idx:03}"),
                scope: SkillScope::UserAgents,
                dir: PathBuf::from(format!("/tmp/u/{idx}")),
                path: PathBuf::from(format!("/tmp/u/{idx}/SKILL.md")),
                description: long_desc.clone(),
                argument_hint: None,
                disable_model_invocation: false,
                user_invocable: true,
                license: None,
                compatibility: None,
                model: None,
                effort: None,
                mode: None,
                bytes: 64,
                estimated_tokens: 60,
                truncated: false,
                bundled_files: Vec::new(),
                shadowed_paths: Vec::new(),
                builtin_content: None,
            });
        }
        skills.push(Skill {
            name: "z-project-critical".to_owned(),
            scope: SkillScope::ProjectMedal,
            dir: PathBuf::from("/tmp/p/z"),
            path: PathBuf::from("/tmp/p/z/SKILL.md"),
            description: "Critical project workflow".to_owned(),
            argument_hint: None,
            disable_model_invocation: false,
            user_invocable: true,
            license: None,
            compatibility: None,
            model: None,
            effort: None,
            mode: None,
            bytes: 64,
            estimated_tokens: 15,
            truncated: false,
            bundled_files: Vec::new(),
            shadowed_paths: Vec::new(),
            builtin_content: None,
        });

        let catalog = format_skills_catalog(&skills);
        assert!(catalog.len() <= MAX_SKILLS_CATALOG_BYTES);
        assert!(catalog.contains("- name: z-project-critical"));
        assert!(catalog.contains("omitted due to catalog size limit"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_project_symlinks_targeting_repo_root_or_dot_git_and_post_discovery_swap() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let medal_home = home.join(".medal");
        let repo = tmp.path().join("repo");
        let sub = repo.join("crates/app");
        let outside = tmp.path().join("outside.txt");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        std::fs::write(repo.join("SKILL.md"), "repo root body").unwrap();
        std::fs::write(repo.join(".git/SKILL.md"), "dot git body").unwrap();

        std::fs::create_dir_all(sub.join(".medal/skills")).unwrap();
        // Symlink to repo root (ancestor of workspace) must be rejected.
        std::os::unix::fs::symlink(&repo, sub.join(".medal/skills/ancestor")).unwrap();
        // Symlink to .git must be rejected.
        std::os::unix::fs::symlink(repo.join(".git"), sub.join(".medal/skills/dotgit")).unwrap();

        let valid_dir = write_skill(
            &sub.join(".medal/skills"),
            "valid",
            "---\ndescription: valid skill\n---\nSafe body",
        );

        let skills = discover_skills_with_home(Some(&home), &medal_home, &sub);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "valid");

        // Post-discovery swap of SKILL.md to an escaping symlink must be blocked by read_skill_body.
        let md_path = valid_dir.join("SKILL.md");
        std::fs::remove_file(&md_path).unwrap();
        std::os::unix::fs::symlink(&outside, &md_path).unwrap();
        assert!(read_skill_body(&skills[0]).is_err());
    }

    #[test]
    fn builtin_medal_guide_skill_is_embedded_and_overridable_by_user_skill() {
        let builtins = builtin_skills();
        let guide = builtins
            .iter()
            .find(|s| s.name == "medal-guide")
            .expect("embedded medal-guide skill must exist");
        assert_eq!(guide.scope, SkillScope::Builtin);
        assert!(guide.builtin_content.is_some());
        assert!(!guide.disable_model_invocation);
        assert!(guide.user_invocable);

        let (body, truncated) = read_skill_body(guide).unwrap();
        assert!(!truncated);
        assert!(body.contains("medal approver schema"));
        assert!(body.contains("medal approver add"));

        let plan = plan_skill_invocation(
            guide,
            "approver",
            false,
            PolicyMode::Standard,
            &ThinkingConfig::disabled(),
            str::to_owned,
        )
        .unwrap();
        assert!(
            plan.prompt
                .starts_with("<skill name=\"medal-guide\" scope=\"builtin\">\n")
        );
        assert!(!plan.prompt.contains("dir=\"\""));

        // discover_skills includes built-in skill by default and lets user skill override it.
        let tmp = tempdir().unwrap();
        let medal_home = tmp.path().join("home/.medal");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&medal_home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        let default_discovered = discover_skills(&medal_home, &repo);
        let default_guide = default_discovered
            .iter()
            .find(|s| s.name == "medal-guide")
            .unwrap();
        assert_eq!(default_guide.scope, SkillScope::Builtin);

        write_skill(
            &medal_home.join("skills"),
            "medal-guide",
            "---\nname: medal-guide\ndescription: Custom override\n---\nCustom guide body",
        );
        let overridden = discover_skills(&medal_home, &repo);
        let custom_guide = overridden.iter().find(|s| s.name == "medal-guide").unwrap();
        assert_eq!(custom_guide.scope, SkillScope::UserMedal);
        assert!(custom_guide.builtin_content.is_none());
        assert_eq!(custom_guide.description, "Custom override");
    }
}
