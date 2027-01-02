//! Shared Git review and read-only diff preparation.
use crate::error::AppError;
use std::fmt::Write as _;
use std::path::{Component, Path};
use std::process::Command as StdCommand;
const MAX_REVIEW_DIFF_CHARS: usize = 48_000;
const MAX_REVIEW_UNTRACKED_FILE_BYTES: usize = 32 * 1024;
const MAX_REVIEW_UNTRACKED_TOTAL_BYTES: usize = 128 * 1024;
const MAX_REVIEW_UNTRACKED_FILES: usize = 100;
const MAX_REVIEW_SKIPPED_NOTICES: usize = 20;
const REVIEW_EXCLUDED_LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "poetry.lock",
    "uv.lock",
    "go.sum",
    "Gemfile.lock",
    "composer.lock",
    "Podfile.lock",
    "bun.lockb",
    "bun.lock",
    "flake.lock",
];

/// 校验并构造安全只读 `git diff` 参数列表：允许常用只读选项与相对路径/提交范围，严格拒绝危险标志。
pub fn parse_safe_diff_args(arg: Option<&str>) -> Result<Vec<String>, AppError> {
    let mut diff_args = vec!["diff".to_owned()];
    let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(diff_args);
    };

    let mut after_double_dash = false;
    for tok in raw.split_whitespace() {
        if after_double_dash {
            validate_safe_diff_pathspec(tok)?;
            diff_args.push(tok.to_owned());
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            diff_args.push("--".to_owned());
            continue;
        }
        if tok.starts_with('-') {
            if is_allowed_diff_flag(tok) {
                diff_args.push(tok.to_owned());
            } else {
                return Err(AppError::Parse(format!(
                    "unsupported or unsafe /diff option '{tok}'"
                )));
            }
            continue;
        }
        validate_safe_diff_ref_or_path(tok)?;
        diff_args.push(tok.to_owned());
    }
    Ok(diff_args)
}

fn is_allowed_diff_flag(tok: &str) -> bool {
    if matches!(
        tok,
        "--stat"
            | "--shortstat"
            | "--numstat"
            | "--name-only"
            | "--name-status"
            | "--staged"
            | "--cached"
            | "--summary"
            | "--word-diff"
            | "--no-color"
    ) {
        return true;
    }
    if let Some(mode) = tok.strip_prefix("--word-diff=") {
        return matches!(mode, "color" | "plain" | "porcelain" | "none");
    }
    if let Some(n) = tok.strip_prefix("-U") {
        return !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
            && n.parse::<usize>().is_ok();
    }
    if let Some(n) = tok.strip_prefix("--unified=") {
        return !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
            && n.parse::<usize>().is_ok();
    }
    false
}

fn validate_safe_diff_pathspec(tok: &str) -> Result<(), AppError> {
    if tok.is_empty() || tok.contains('\0') || tok.starts_with(":(") {
        return Err(AppError::Parse(format!(
            "unsafe /diff path argument '{tok}'"
        )));
    }
    let has_unsafe_component = Path::new(tok).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if has_unsafe_component {
        return Err(AppError::Parse(format!(
            "unsafe /diff path argument '{tok}' (only workspace-relative paths are allowed)"
        )));
    }
    Ok(())
}

fn validate_safe_diff_ref_or_path(tok: &str) -> Result<(), AppError> {
    if tok.is_empty() || tok.contains('\0') || tok.starts_with(":(") || tok.starts_with('-') {
        return Err(AppError::Parse(format!("unsafe /diff argument '{tok}'")));
    }
    let has_unsafe_component = Path::new(tok).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if has_unsafe_component {
        return Err(AppError::Parse(format!(
            "unsafe /diff argument '{tok}' (absolute or parent-traversing paths are not allowed)"
        )));
    }
    Ok(())
}

fn is_review_excluded_lockfile(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| REVIEW_EXCLUDED_LOCKFILES.contains(&name))
}

fn review_lockfile_pathspecs() -> Vec<String> {
    let mut specs = Vec::with_capacity(1 + REVIEW_EXCLUDED_LOCKFILES.len() * 2);
    specs.push(".".to_owned());
    for lock in REVIEW_EXCLUDED_LOCKFILES {
        specs.push(format!(":(exclude){lock}"));
        specs.push(format!(":(exclude)*/{lock}"));
    }
    specs
}

fn run_git_review_capture(workspace_root: &Path, prefix: &[&str]) -> Result<String, AppError> {
    let specs = review_lockfile_pathspecs();
    let mut args: Vec<&str> = Vec::with_capacity(prefix.len() + 1 + specs.len());
    args.extend_from_slice(prefix);
    args.push("--");
    args.extend(specs.iter().map(String::as_str));
    run_git_capture(workspace_root, &args)
}

fn push_review_skip_notice(
    out: &mut String,
    skipped_notices: &mut usize,
    omitted_skipped_notices: &mut usize,
    rel: &str,
    reason: &str,
) {
    if *skipped_notices < MAX_REVIEW_SKIPPED_NOTICES {
        *skipped_notices = skipped_notices.saturating_add(1);
        let _ = writeln!(
            out,
            "diff --git a/{rel} b/{rel}\nnew file (untracked)\n[{reason}]\n"
        );
    } else {
        *omitted_skipped_notices = omitted_skipped_notices.saturating_add(1);
    }
}

#[allow(clippy::too_many_lines)]
fn collect_untracked_review_section(workspace_root: &Path) -> Result<String, AppError> {
    let output = StdCommand::new("git")
        .args([
            "--no-optional-locks",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(workspace_root)
        .output()
        .map_err(|err| AppError::Config(format!("failed to invoke git: {err}")))?;
    if !output.status.success() {
        return Ok(String::new());
    }

    let mut out = String::new();
    let mut total_bytes = 0usize;
    let mut included_files = 0usize;
    let mut omitted_count = 0usize;
    let mut skipped_notices = 0usize;
    let mut omitted_skipped_notices = 0usize;

    for raw_entry in output.stdout.split(|&b| b == 0) {
        if raw_entry.is_empty() {
            continue;
        }
        let Ok(rel) = std::str::from_utf8(raw_entry) else {
            continue;
        };
        let rel_path = Path::new(rel);
        if is_review_excluded_lockfile(rel_path) {
            continue;
        }
        if total_bytes >= MAX_REVIEW_UNTRACKED_TOTAL_BYTES
            || included_files >= MAX_REVIEW_UNTRACKED_FILES
        {
            omitted_count = omitted_count.saturating_add(1);
            continue;
        }
        let full_path = workspace_root.join(rel_path);
        let Ok(meta) = std::fs::symlink_metadata(&full_path) else {
            continue;
        };
        if meta.is_symlink() || !meta.is_file() {
            continue;
        }
        let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
        if file_len > MAX_REVIEW_UNTRACKED_FILE_BYTES {
            push_review_skip_notice(
                &mut out,
                &mut skipped_notices,
                &mut omitted_skipped_notices,
                rel,
                &format!(
                    "skipped oversized untracked file: {file_len} bytes > {MAX_REVIEW_UNTRACKED_FILE_BYTES} bytes"
                ),
            );
            continue;
        }
        if total_bytes.saturating_add(file_len) > MAX_REVIEW_UNTRACKED_TOTAL_BYTES {
            omitted_count = omitted_count.saturating_add(1);
            continue;
        }
        let Ok(bytes) = std::fs::read(&full_path) else {
            continue;
        };
        if bytes.len() > MAX_REVIEW_UNTRACKED_FILE_BYTES {
            push_review_skip_notice(
                &mut out,
                &mut skipped_notices,
                &mut omitted_skipped_notices,
                rel,
                &format!(
                    "skipped oversized untracked file: {} bytes > {MAX_REVIEW_UNTRACKED_FILE_BYTES} bytes",
                    bytes.len()
                ),
            );
            continue;
        }
        if total_bytes.saturating_add(bytes.len()) > MAX_REVIEW_UNTRACKED_TOTAL_BYTES {
            omitted_count = omitted_count.saturating_add(1);
            continue;
        }
        let is_binary = bytes.iter().take(8192).any(|&b| b == 0);
        let Ok(text) = std::str::from_utf8(&bytes) else {
            push_review_skip_notice(
                &mut out,
                &mut skipped_notices,
                &mut omitted_skipped_notices,
                rel,
                "skipped binary/non-UTF-8 untracked file",
            );
            continue;
        };
        if is_binary {
            push_review_skip_notice(
                &mut out,
                &mut skipped_notices,
                &mut omitted_skipped_notices,
                rel,
                "skipped binary untracked file",
            );
            continue;
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        included_files = included_files.saturating_add(1);
        let line_count = text.lines().count();
        let _ = writeln!(out, "diff --git a/{rel} b/{rel}");
        let _ = writeln!(out, "new file (untracked)");
        let _ = writeln!(out, "--- /dev/null");
        let _ = writeln!(out, "+++ b/{rel}");
        let _ = writeln!(out, "@@ -0,0 +1,{line_count} @@");
        for line in text.lines() {
            let _ = writeln!(out, "+{line}");
        }
        out.push('\n');
    }

    if omitted_skipped_notices > 0 {
        let _ = writeln!(
            out,
            "... [{omitted_skipped_notices} additional skipped untracked file notice(s) omitted]"
        );
    }
    if omitted_count > 0 {
        let _ = writeln!(
            out,
            "... [{omitted_count} additional untracked file(s) omitted due to {MAX_REVIEW_UNTRACKED_TOTAL_BYTES}-byte / {MAX_REVIEW_UNTRACKED_FILES}-file review cap]"
        );
    }
    Ok(out)
}

/// 收集 Git 变更并构造结构化代码审查提示词（供 `/review` 与 `medal review` 共用）。
pub fn prepare_review_prompt(
    workspace_root: &Path,
    uncommitted: bool,
    base: Option<&str>,
    commit: Option<&str>,
    extra_instructions: &str,
    expand_focus: impl FnOnce(&str) -> String,
) -> Result<String, AppError> {
    if usize::from(uncommitted) + usize::from(base.is_some()) + usize::from(commit.is_some()) > 1
        || base
            .into_iter()
            .chain(commit)
            .any(|r| r.is_empty() || r.starts_with('-'))
    {
        return Err(AppError::Parse(
            "use one review scope and a valid Git ref".into(),
        ));
    }
    let (scope_label, diff_text) = if let Some(sha) = commit {
        (
            format!("commit {sha}"),
            run_git_review_capture(workspace_root, &["show", "--stat", "--patch", sha])?,
        )
    } else if let Some(base_ref) = base {
        let range = format!("{base_ref}...HEAD");
        (
            format!("changes against base '{base_ref}'"),
            run_git_review_capture(workspace_root, &["diff", &range])?,
        )
    } else {
        let status = run_git_capture(workspace_root, &["status", "--short"])?;
        let unstaged = run_git_review_capture(workspace_root, &["diff"])?;
        let staged = run_git_review_capture(workspace_root, &["diff", "--cached"])?;
        let untracked = collect_untracked_review_section(workspace_root)?;
        if status.trim().is_empty()
            && unstaged.trim().is_empty()
            && staged.trim().is_empty()
            && untracked.trim().is_empty()
        {
            if uncommitted {
                return Err(AppError::Config(
                    "no uncommitted changes found in workspace".to_owned(),
                ));
            }
            (
                "latest commit HEAD".to_owned(),
                run_git_review_capture(workspace_root, &["show", "--stat", "--patch", "HEAD"])?,
            )
        } else {
            let mut combined = String::new();
            if !status.trim().is_empty() {
                let _ = writeln!(combined, "Status:\n{}\n", status.trim_end());
            }
            if !staged.trim().is_empty() {
                let _ = writeln!(combined, "Staged diff:\n{}\n", staged.trim_end());
            }
            if !unstaged.trim().is_empty() {
                let _ = writeln!(combined, "Unstaged diff:\n{}\n", unstaged.trim_end());
            }
            if !untracked.trim().is_empty() {
                let _ = writeln!(combined, "Untracked new files:\n{}\n", untracked.trim_end());
            }
            ("uncommitted working tree changes".to_owned(), combined)
        }
    };

    if diff_text.trim().is_empty() {
        return Err(AppError::Config(format!("no diff found for {scope_label}")));
    }

    let bounded_diff: String = diff_text.chars().take(MAX_REVIEW_DIFF_CHARS).collect();
    let truncated_note = if diff_text.chars().count() > MAX_REVIEW_DIFF_CHARS {
        "\n... [diff truncated for review prompt; use read_file for full files]\n"
    } else {
        ""
    };

    let mut prompt = format!(
        "Perform a thorough, factual code review of {scope_label}.\nFocus on bugs, security/safety risks, edge cases, missing tests, and subtle regressions. Cite exact file paths and line numbers.\n"
    );
    if !extra_instructions.trim().is_empty() {
        let focus = expand_focus(extra_instructions.trim());
        let _ = writeln!(prompt, "\nAdditional focus:\n{focus}");
    }
    let _ = write!(prompt, "\n```diff\n{bounded_diff}{truncated_note}\n```");
    Ok(prompt)
}

pub fn run_git_capture(workspace_root: &Path, args: &[&str]) -> Result<String, AppError> {
    let mut git = StdCommand::new("git");
    git.arg("--no-optional-locks");
    if let [sub @ ("show" | "diff"), rest @ ..] = args {
        git.args([*sub, "--no-ext-diff", "--no-textconv"])
            .args(rest);
    } else {
        git.args(args);
    }
    let output = git
        .current_dir(workspace_root)
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|err| AppError::Config(format!("failed to invoke git: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::Config(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[test]
    fn parse_safe_diff_args_allows_read_only_flags_and_blocks_dangerous_ones() {
        assert_eq!(parse_safe_diff_args(None).unwrap(), vec!["diff"]);
        assert_eq!(
            parse_safe_diff_args(Some("--stat --staged --no-color -U5 --unified=3")).unwrap(),
            vec![
                "diff",
                "--stat",
                "--staged",
                "--no-color",
                "-U5",
                "--unified=3"
            ]
        );
        assert_eq!(
            parse_safe_diff_args(Some(
                "--shortstat --numstat --name-only --name-status --cached --summary --word-diff --word-diff=plain main..HEAD -- src/lib.rs"
            ))
            .unwrap(),
            vec![
                "diff",
                "--shortstat",
                "--numstat",
                "--name-only",
                "--name-status",
                "--cached",
                "--summary",
                "--word-diff",
                "--word-diff=plain",
                "main..HEAD",
                "--",
                "src/lib.rs"
            ]
        );
        assert_eq!(
            parse_safe_diff_args(Some("HEAD~1")).unwrap(),
            vec!["diff", "HEAD~1"]
        );

        for dangerous in [
            "--ext-diff",
            "--output=/tmp/pwn",
            "--output /tmp/pwn",
            "-c core.pager=sh",
            "--exec-path=/tmp",
            "--upload-pack=sh",
            "--git-dir=/tmp",
            "--work-tree=/",
            "--textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--no-index /etc/passwd /dev/null",
            "--word-diff=evil",
            "-Uabc",
            "-- ../escape.rs",
            "-- /etc/passwd",
            "../escape.rs",
        ] {
            assert!(
                parse_safe_diff_args(Some(dangerous)).is_err(),
                "expected '{dangerous}' to be rejected"
            );
        }
    }

    #[test]
    fn prepare_review_prompt_excludes_lockfiles_and_includes_untracked_files() {
        let dir = tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);

        std::fs::create_dir_all(dir.path().join("web")).unwrap();
        std::fs::write(dir.path().join("src.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        std::fs::write(dir.path().join("Cargo.lock"), "v1-lock-content\n").unwrap();
        std::fs::write(dir.path().join("web/package-lock.json"), "{ \"v\": 1 }\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);

        // Modify tracked source + lockfiles + add untracked text, lockfile, binary, and oversized files.
        std::fs::write(dir.path().join("src.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
        std::fs::write(dir.path().join("Cargo.lock"), "SECRET_LOCK_NOISE_ROOT\n").unwrap();
        std::fs::write(
            dir.path().join("web/package-lock.json"),
            "{ \"noise\": \"SECRET_LOCK_NOISE_NESTED\" }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("new_module.rs"),
            "pub fn hello_untracked() -> &'static str { \"hi\" }\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("uv.lock"), "UNTRACKED_LOCK_NOISE\n").unwrap();
        std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2, 3, 4]).unwrap();
        std::fs::write(
            dir.path().join("huge.txt"),
            "x".repeat(MAX_REVIEW_UNTRACKED_FILE_BYTES + 100),
        )
        .unwrap();

        let prompt =
            prepare_review_prompt(dir.path(), true, None, None, "", str::to_owned).unwrap();
        assert!(prompt.contains("pub fn v() -> u32 { 2 }"), "{prompt}");
        assert!(
            !prompt.contains("SECRET_LOCK_NOISE_ROOT"),
            "root Cargo.lock diff should be excluded:\n{prompt}"
        );
        assert!(
            !prompt.contains("SECRET_LOCK_NOISE_NESTED"),
            "nested package-lock.json diff should be excluded:\n{prompt}"
        );
        assert!(
            prompt.contains("hello_untracked"),
            "untracked new_module.rs should be included:\n{prompt}"
        );
        assert!(
            !prompt.contains("UNTRACKED_LOCK_NOISE"),
            "untracked uv.lock should be excluded:\n{prompt}"
        );
        assert!(
            prompt.contains("skipped binary") && prompt.contains("blob.bin"),
            "binary untracked file should be noted and skipped:\n{prompt}"
        );
        assert!(
            prompt.contains("skipped oversized untracked file") && prompt.contains("huge.txt"),
            "oversized untracked file should be noted and skipped:\n{prompt}"
        );
    }

    #[test]
    fn collect_untracked_review_section_caps_file_count_and_skipped_notices() {
        let dir = tempdir().unwrap();
        assert!(
            StdCommand::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );

        // 1. Over 100 small untracked files -> bounded at MAX_REVIEW_UNTRACKED_FILES with omission summary
        for i in 0..115 {
            std::fs::write(dir.path().join(format!("f_{i:03}.txt")), "hello\n").unwrap();
        }
        // 2. Over 20 oversized untracked files -> skipped notices capped at MAX_REVIEW_SKIPPED_NOTICES
        let oversized = "z".repeat(MAX_REVIEW_UNTRACKED_FILE_BYTES + 16);
        for i in 0..25 {
            std::fs::write(dir.path().join(format!("big_{i:02}.txt")), &oversized).unwrap();
        }

        let section = collect_untracked_review_section(dir.path()).unwrap();
        assert_eq!(
            section.matches("skipped oversized untracked file").count(),
            MAX_REVIEW_SKIPPED_NOTICES
        );
        assert!(
            section.contains("5 additional skipped untracked file notice(s) omitted"),
            "{section}"
        );
        assert!(
            section.contains("15 additional untracked file(s) omitted"),
            "{section}"
        );
    }
}
