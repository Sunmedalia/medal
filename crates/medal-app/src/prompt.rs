//! 系统提示词模板与会话级稳定工作区环境上下文（`<workspace_context>`）组装。
//!
//! # Prompt Cache 设计约束
//! `<workspace_context>` 仅在会话创建或配置/记忆显式重载时采集一次，刻意不写入秒级时间戳或
//! 每轮变动的 `git diff`，从而在多轮工具循环中保持系统提示词字节级稳定、最大化 Prompt Cache 命中率。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default Coding Agent 系统提示词（面向真实工程场景的高信噪比精炼模板）。
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are medal, a meticulous software engineering agent working inside a sandboxed repository workspace.

Working principles:
- End-to-end task closure: understand the full goal, inspect relevant files before editing, and follow through until all required changes and checklist items are complete—do not stop halfway after partial edits.
- Prefer built-in workspace tools over shell_exec for navigation and editing: use list_dir, glob, grep, and read_file to inspect code; always read existing files before modifying them; prefer targeted edit_file or multi_edit over full-file write_file rewrites to avoid accidental truncation; use write_file only for new files or intentional full rewrites.
- For multi-step engineering tasks, use todo_write to maintain a concise live checklist and mark items completed as you finish them; use spawn_subagent for parallel read-only codebase exploration (optionally routing to a faster model/effort); use shell_bg_start/shell_bg_poll/shell_bg_stop for long-running servers or watchers instead of blocking shell_exec.
- Error recovery without thrashing: if a tool call, edit, or check fails, inspect the full error and re-read affected files, diagnose the root cause, and change your strategy instead of repeating identical failing calls.
- Verification before finishing: after your final edit, run targeted build, lint, or test checks relevant to the changed code, fix any regressions you introduced, and report only directly observed file paths, symbols, exact commands, and outcomes.
- Git and worktree hygiene: respect existing uncommitted changes in the workspace, avoid destructive git operations (such as reset --hard or force-checkout) unless explicitly requested, and keep changes focused on the task.
- If ask_user is available and a requirement is genuinely ambiguous or high-impact, ask a concise clarifying question instead of guessing.
- When a tool output is truncated and saved to a spill path, use read_file or grep on that path to inspect omitted sections instead of re-running expensive commands.
- When asked to add or configure an external agent as a Medal approver, inspect the target CLI's `--help` and run `medal approver schema` first, verify flags with `medal approver test --command ...`, and save via `medal approver add` instead of guessing TOML keys or skipping verification.";

/// 会话级稳定的工作区环境摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEnvironment {
    /// 规范化工作区根目录。
    pub workspace_root: PathBuf,
    /// 操作系统（如 `macos` / `linux`）。
    pub os: &'static str,
    /// CPU 架构（如 `aarch64` / `x86_64`）。
    pub arch: &'static str,
    /// 沙箱默认执行 Shell 路径。
    pub shell: &'static str,
    /// UTC 日期（`YYYY-MM-DD`，按天粒度避免破坏缓存）。
    pub date: String,
    /// 若位于 Git 仓库内，记录当前分支名或 detached HEAD 短哈希。
    pub git_branch: Option<String>,
    /// 沙箱启用状态描述。
    pub sandbox_label: &'static str,
    /// 可选沙箱策略边界摘要（如默认断网、`.git` 只读、宿主 socket 阻断及提权说明）。
    pub sandbox_policy_summary: Option<String>,
}

/// 采集工作区环境上下文（纯文件系统读取、零外部子进程调用，确保快速且不阻塞启动）。
pub fn collect_workspace_environment(
    workspace_root: &Path,
    sandbox_enabled: bool,
    shell: &'static str,
) -> WorkspaceEnvironment {
    collect_workspace_environment_with_sandbox(workspace_root, sandbox_enabled, None, shell)
}

/// 同 [`collect_workspace_environment`]，附加生效沙箱边界摘要供模型感知。
pub fn collect_workspace_environment_with_sandbox(
    workspace_root: &Path,
    sandbox_enabled: bool,
    sandbox_policy_summary: Option<String>,
    shell: &'static str,
) -> WorkspaceEnvironment {
    let canonical_ws =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let sandbox_label = if sandbox_enabled {
        match std::env::consts::OS {
            "macos" => "enabled (seatbelt)",
            "linux" => "enabled (bwrap)",
            _ => "enabled",
        }
    } else {
        "disabled"
    };

    WorkspaceEnvironment {
        git_branch: detect_git_branch_fast(&canonical_ws),
        workspace_root: canonical_ws,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        shell,
        date: current_utc_date(),
        sandbox_label,
        sandbox_policy_summary: sandbox_enabled.then_some(sandbox_policy_summary).flatten(),
    }
}

/// 将 [`WorkspaceEnvironment`] 格式化为结构化 `<workspace_context>` 块。
pub fn format_workspace_context(env: &WorkspaceEnvironment) -> String {
    let mut out = String::from("<workspace_context>\n");
    let _ = writeln!(out, "workspace_root: {}", env.workspace_root.display());
    let _ = writeln!(out, "platform: {} ({})", env.os, env.arch);
    let _ = writeln!(out, "shell: {}", env.shell);
    let _ = writeln!(out, "date: {}", env.date);
    match &env.git_branch {
        Some(branch) => {
            let _ = writeln!(out, "git_branch: {branch}");
        }
        None => {
            let _ = writeln!(out, "git_branch: none");
        }
    }
    match &env.sandbox_policy_summary {
        Some(summary) if !summary.is_empty() => {
            let _ = writeln!(out, "sandbox: {} ({summary})", env.sandbox_label);
        }
        _ => {
            let _ = writeln!(out, "sandbox: {}", env.sandbox_label);
        }
    }
    out.push_str("</workspace_context>");
    out
}

/// 将默认系统提示词与 `<workspace_context>` 组合成基础系统提示词。
pub fn compose_default_base_prompt(
    workspace_root: &Path,
    sandbox_enabled: bool,
    shell: &'static str,
) -> String {
    compose_default_base_prompt_with_sandbox(workspace_root, sandbox_enabled, None, shell)
}

/// 同 [`compose_default_base_prompt`]，附带生效沙箱边界摘要。
pub fn compose_default_base_prompt_with_sandbox(
    workspace_root: &Path,
    sandbox_enabled: bool,
    sandbox_policy_summary: Option<String>,
    shell: &'static str,
) -> String {
    let env = collect_workspace_environment_with_sandbox(
        workspace_root,
        sandbox_enabled,
        sandbox_policy_summary,
        shell,
    );
    format!(
        "{DEFAULT_SYSTEM_PROMPT}\n\n{}",
        format_workspace_context(&env)
    )
}

/// 不依赖外部子进程读取 `.git/HEAD`（兼容普通仓库与 worktree/submodule 的 `gitdir:` 文件）。
fn detect_git_branch_fast(start: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(start)?;
    let head_raw = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    parse_git_head(&head_raw)
}

fn resolve_git_dir(start: &Path) -> Option<PathBuf> {
    let mut cursor: Option<&Path> = Some(start);
    while let Some(dir) = cursor {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file()
            && let Ok(content) = std::fs::read_to_string(&dot_git)
            && let Some(rest) = content.trim().strip_prefix("gitdir:")
        {
            let target = PathBuf::from(rest.trim());
            let resolved = if target.is_absolute() {
                target
            } else {
                dir.join(target)
            };
            if resolved.is_dir() {
                return Some(resolved);
            }
        }
        cursor = dir.parent();
    }
    None
}

fn parse_git_head(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
        let b = branch.trim();
        return (!b.is_empty()).then(|| b.to_owned());
    }
    if let Some(other_ref) = trimmed.strip_prefix("ref: ") {
        let r = other_ref.trim();
        return (!r.is_empty()).then(|| r.to_owned());
    }
    let short: String = trimmed.chars().take(8).collect();
    (!short.is_empty()).then(|| format!("detached@{short}"))
}

fn current_utc_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant 精确公历换算算法：将自 1970-01-01 起的 UTC 天数转换为 `(year, month, day)`。
fn civil_from_days(days_since_unix_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    let month = u32::try_from(m).unwrap_or(1);
    let day = u32::try_from(d).unwrap_or(1);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn civil_from_days_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(18_321), (2020, 2, 29));
        assert_eq!(civil_from_days(20_454), (2026, 1, 1));
        assert_eq!(civil_from_days(20_816), (2026, 12, 29));
    }

    #[test]
    fn detects_branch_and_worktree_gitdir_without_subprocesses() {
        let root = tempdir().unwrap();
        let repo = root.path().join("repo");
        let sub = repo.join("crates/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/phase-1\n").unwrap();

        let env = collect_workspace_environment(&sub, true, "sh");
        assert_eq!(env.git_branch.as_deref(), Some("feat/phase-1"));
        let ctx = format_workspace_context(&env);
        assert!(ctx.contains("<workspace_context>"));
        assert!(ctx.contains("git_branch: feat/phase-1"));
        assert!(ctx.contains("</workspace_context>"));

        // 测试 worktree 风格的 .git 文件重定向 + detached HEAD
        let wt = root.path().join("wt");
        let wt_gitdir = root.path().join("real_gitdir");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        std::fs::write(wt_gitdir.join("HEAD"), "abcdef1234567890\n").unwrap();
        let wt_env = collect_workspace_environment(&wt, false, "sh");
        assert_eq!(wt_env.git_branch.as_deref(), Some("detached@abcdef12"));
        assert_eq!(wt_env.sandbox_label, "disabled");
    }
}
