//! Shared Git review and read-only diff preparation.
use crate::error::AppError;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Component, Path};
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_REVIEW_DIFF_CHARS: usize = 48_000;
/// Hard byte cap read from a single git review diff before truncation (`4x` char cap for UTF-8).
const MAX_REVIEW_DIFF_BYTES: usize = MAX_REVIEW_DIFF_CHARS * 4;
/// Default safety byte cap for general `run_git_capture` calls (4 MiB).
const MAX_GIT_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
/// Default safety byte cap for `git ls-files` untracked enumeration (2 MiB).
const MAX_UNTRACKED_LIST_BYTES: usize = 2 * 1024 * 1024;
/// Maximum stderr bytes captured from a git subprocess.
const MAX_GIT_STDERR_BYTES: usize = 64 * 1024;
/// Default timeout applied to blocking git subprocess invocations.
const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(15);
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

fn run_git_review_capture(
    workspace_root: &Path,
    prefix: &[&str],
) -> Result<(String, bool), AppError> {
    let specs = review_lockfile_pathspecs();
    let mut args: Vec<&str> = Vec::with_capacity(prefix.len() + 1 + specs.len());
    args.extend_from_slice(prefix);
    args.push("--");
    args.extend(specs.iter().map(String::as_str));
    run_git_capture_bounded(
        workspace_root,
        &args,
        MAX_REVIEW_DIFF_BYTES,
        DEFAULT_GIT_TIMEOUT,
    )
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
fn collect_untracked_review_section(workspace_root: &Path) -> String {
    let Ok((raw_list, _)) = run_git_raw_bounded(
        workspace_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        MAX_UNTRACKED_LIST_BYTES,
        DEFAULT_GIT_TIMEOUT,
    ) else {
        return String::new();
    };

    let mut out = String::new();
    let mut total_bytes = 0usize;
    let mut included_files = 0usize;
    let mut omitted_count = 0usize;
    let mut skipped_notices = 0usize;
    let mut omitted_skipped_notices = 0usize;

    for raw_entry in raw_list.split(|&b| b == 0) {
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
    out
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
    let (scope_label, diff_text, capture_truncated) = if let Some(sha) = commit {
        let (diff, truncated) =
            run_git_review_capture(workspace_root, &["show", "--stat", "--patch", sha])?;
        (format!("commit {sha}"), diff, truncated)
    } else if let Some(base_ref) = base {
        let range = format!("{base_ref}...HEAD");
        let (diff, truncated) = run_git_review_capture(workspace_root, &["diff", &range])?;
        (
            format!("changes against base '{base_ref}'"),
            diff,
            truncated,
        )
    } else {
        let status = run_git_capture(workspace_root, &["status", "--short"])?;
        let (unstaged, unstaged_trunc) = run_git_review_capture(workspace_root, &["diff"])?;
        let (staged, staged_trunc) = run_git_review_capture(workspace_root, &["diff", "--cached"])?;
        let untracked = collect_untracked_review_section(workspace_root);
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
            let (diff, truncated) =
                run_git_review_capture(workspace_root, &["show", "--stat", "--patch", "HEAD"])?;
            ("latest commit HEAD".to_owned(), diff, truncated)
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
            (
                "uncommitted working tree changes".to_owned(),
                combined,
                unstaged_trunc || staged_trunc,
            )
        }
    };

    if diff_text.trim().is_empty() {
        return Err(AppError::Config(format!("no diff found for {scope_label}")));
    }

    let mut chars = diff_text.chars();
    let bounded_diff: String = chars.by_ref().take(MAX_REVIEW_DIFF_CHARS).collect();
    let truncated_note = if capture_truncated || chars.next().is_some() {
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

/// Run a read-only `git` subprocess with a bounded stdout cap and timeout.
///
/// Stops reading and terminates the child once `max_bytes` of stdout have been captured,
/// returning `(output, was_truncated)`.
pub fn run_git_capture_bounded(
    workspace_root: &Path,
    args: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<(String, bool), AppError> {
    let (bytes, truncated) = run_git_raw_bounded(workspace_root, args, max_bytes, timeout)?;
    Ok((utf8_lossy_bounded(&bytes, truncated), truncated))
}

fn utf8_lossy_bounded(bytes: &[u8], truncated: bool) -> String {
    if !truncated {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    // Avoid turning a split multi-byte UTF-8 sequence at the byte cap into a trailing U+FFFD.
    let mut end = bytes.len();
    for back in 0..4.min(bytes.len()) {
        let candidate = bytes.len() - back;
        match std::str::from_utf8(&bytes[..candidate]) {
            Ok(valid) => return valid.to_owned(),
            Err(err) => {
                if err.error_len().is_none() {
                    end = err.valid_up_to();
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn run_git_raw_bounded(
    workspace_root: &Path,
    args: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<(Vec<u8>, bool), AppError> {
    let mut git = StdCommand::new("git");
    git.arg("--no-optional-locks");
    if let [sub @ ("show" | "diff"), rest @ ..] = args {
        git.args([*sub, "--no-ext-diff", "--no-textconv"])
            .args(rest);
    } else {
        git.args(args);
    }
    let mut child = git
        .current_dir(workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .spawn()
        .map_err(|err| AppError::Config(format!("failed to invoke git: {err}")))?;

    let hit_cap = Arc::new(AtomicBool::new(false));
    let cap_flag = Arc::clone(&hit_cap);
    let stdout_handle = child.stdout.take().map(|mut reader| {
        std::thread::spawn(move || {
            let cap = max_bytes.saturating_add(1);
            let mut buf = Vec::with_capacity(cap.min(64 * 1024));
            let mut chunk = [0u8; 8192];
            while buf.len() < cap {
                let want = (cap - buf.len()).min(chunk.len());
                match reader.read(&mut chunk[..want]) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            if buf.len() > max_bytes {
                buf.truncate(max_bytes);
                cap_flag.store(true, Ordering::Release);
            }
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|reader| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = reader
                .take(MAX_GIT_STDERR_BYTES as u64)
                .read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if hit_cap.load(Ordering::Acquire) {
            let _ = child.kill();
            break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let truncated = hit_cap.load(Ordering::Acquire);

    if timed_out {
        return Err(AppError::Config(format!(
            "git {} timed out after {}s",
            args.join(" "),
            timeout.as_secs()
        )));
    }
    if !truncated && !status.is_some_and(|st| st.success()) {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(AppError::Config(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok((stdout_bytes, truncated))
}

pub fn run_git_capture(workspace_root: &Path, args: &[&str]) -> Result<String, AppError> {
    let (out, _) = run_git_capture_bounded(
        workspace_root,
        args,
        MAX_GIT_CAPTURE_BYTES,
        DEFAULT_GIT_TIMEOUT,
    )?;
    Ok(out)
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

        let section = collect_untracked_review_section(dir.path());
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

    #[test]
    fn run_git_capture_bounded_truncates_large_diffs_without_error() {
        let dir = tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(dir.path().join("big.txt"), "a\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.path().join("big.txt"), "hello world\n".repeat(4000)).unwrap();

        let (out, truncated) =
            run_git_capture_bounded(dir.path(), &["diff"], 1024, Duration::from_secs(5)).unwrap();
        assert!(truncated, "expected large diff to be truncated");
        assert!(out.len() <= 1024);
        assert!(out.contains("big.txt"));
    }
}
