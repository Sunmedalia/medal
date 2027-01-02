//! Async Git status, commit log, diff viewer, GitHub CLI (`gh`) PR inspection/creation,
//! and AI code-review prompt preparation helpers for Medal Desktop.

use std::fmt::Write as _;
use std::io::{ErrorKind, Read as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use medal_app::review::prepare_review_prompt;
use serde_json::Value;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::runtime::protocol::{
    GhPrState, GitCommitEntry, GitFileChangeKind, GitFileEntry, GitOverviewView, PullRequestView,
    ReviewScope,
};

const MAX_RECENT_COMMITS: usize = 20;
/// Maximum file status entries retained in [`GitOverviewView::files`].
pub const MAX_OVERVIEW_FILES: usize = 500;
/// Maximum local branches retained in [`GitOverviewView::branches`].
pub const MAX_OVERVIEW_BRANCHES: usize = 200;
const MAX_UNTRACKED_PREVIEW_BYTES: usize = 128 * 1024;
/// Maximum bytes read from `git diff` / `git show` before truncating with a clear notice.
pub const MAX_GIT_DIFF_BYTES: usize = 512 * 1024;
const MAX_GIT_STATUS_BYTES: usize = 2 * 1024 * 1024;
const MAX_GIT_STDERR_BYTES: usize = 64 * 1024;
const GIT_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const GIT_PUSH_TIMEOUT: Duration = Duration::from_secs(30);
const GH_VIEW_TIMEOUT: Duration = Duration::from_secs(8);
const GH_CREATE_TIMEOUT: Duration = Duration::from_secs(30);
/// TTL for caching `gh pr view` results (and `NotAuthenticated` negative results).
pub const GH_PR_CACHE_TTL: Duration = Duration::from_secs(30);
/// Longer negative TTL when `gh` binary is not installed on the host.
const GH_NOT_INSTALLED_TTL: Duration = Duration::from_mins(5);

#[derive(Debug, Clone)]
struct CachedGhPr {
    state: GhPrState,
    fetched_at: Instant,
}

/// Per-workspace TTL & negative cache avoiding redundant `gh pr view` network spawns.
#[derive(Debug, Default)]
pub struct GhPrCache {
    entry: Mutex<Option<CachedGhPr>>,
}

impl GhPrCache {
    /// Create an empty [`GhPrCache`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear any cached PR lookup (called on branch switch, push, or PR creation).
    pub async fn invalidate(&self) {
        *self.entry.lock().await = None;
    }

    async fn get_fresh(&self) -> Option<GhPrState> {
        let guard = self.entry.lock().await;
        let cached = guard.as_ref()?;
        let ttl = match cached.state {
            GhPrState::NotInstalled => GH_NOT_INSTALLED_TTL,
            GhPrState::Ready(_) | GhPrState::NoPr | GhPrState::NotAuthenticated => GH_PR_CACHE_TTL,
            GhPrState::Loading | GhPrState::Error(_) => return None,
        };
        (cached.fetched_at.elapsed() < ttl).then(|| cached.state.clone())
    }

    async fn put(&self, state: GhPrState) {
        if matches!(
            state,
            GhPrState::Ready(_)
                | GhPrState::NoPr
                | GhPrState::NotInstalled
                | GhPrState::NotAuthenticated
        ) {
            *self.entry.lock().await = Some(CachedGhPr {
                state,
                fetched_at: Instant::now(),
            });
        }
    }
}

/// Collect Git branch/upstream/ahead-behind, staged/unstaged/untracked files, recent 20 commits,
/// and GitHub PR status via `gh` for `workspace`.
pub async fn collect_git_overview(workspace: &Path) -> GitOverviewView {
    let git_part = local_overview(workspace).await;

    if !git_part.is_git_repo {
        return git_part;
    }

    let pr_state = query_github_pr(workspace).await;
    GitOverviewView {
        pr_state,
        ..git_part
    }
}

/// Load a bounded unified diff for a single workspace-relative `path` (staged, unstaged, or untracked).
pub async fn load_git_file_diff(
    workspace: &Path,
    path: &str,
    staged: bool,
) -> Result<String, String> {
    let rel = validate_relative_git_path(path)?;
    let (mut diff, truncated) = if staged {
        run_git_async(
            workspace,
            &["diff", "--cached", "--", &rel],
            MAX_GIT_DIFF_BYTES,
            GIT_CMD_TIMEOUT,
        )
        .await?
    } else {
        run_git_async(
            workspace,
            &["diff", "--", &rel],
            MAX_GIT_DIFF_BYTES,
            GIT_CMD_TIMEOUT,
        )
        .await?
    };
    if truncated {
        append_diff_truncation_marker(&mut diff);
        return Ok(diff);
    }
    if !diff.trim().is_empty() || staged {
        return Ok(diff);
    }

    // Fallback for untracked files: confirm the file is actually untracked, stays within
    // the canonical workspace root, and read at most `MAX_UNTRACKED_PREVIEW_BYTES + 1` bytes.
    let untracked = run_git_async(
        workspace,
        &[
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
            "--",
            &rel,
        ],
        MAX_GIT_STATUS_BYTES,
        GIT_CMD_TIMEOUT,
    )
    .await
    .is_ok_and(|(out, _)| !out.trim().is_empty());
    if !untracked {
        return Ok(diff);
    }

    let ws = workspace.to_path_buf();
    tokio::task::spawn_blocking(move || read_untracked_file_preview_blocking(&ws, &rel))
        .await
        .map_err(|err| format!("git untracked preview task failed: {err}"))?
}

/// Load bounded `git show --stat --patch <sha>` for a single commit SHA or Git ref.
pub async fn load_git_commit_diff(workspace: &Path, sha: &str) -> Result<String, String> {
    let clean_ref = validate_git_ref(sha)?;
    let (mut diff, truncated) = run_git_async(
        workspace,
        &["show", "--stat", "--patch", &clean_ref],
        MAX_GIT_DIFF_BYTES,
        GIT_CMD_TIMEOUT,
    )
    .await?;
    if truncated {
        append_diff_truncation_marker(&mut diff);
    }
    Ok(diff)
}

/// Load bounded `git diff --stat --patch <base_ref>...HEAD` for branch/PR diff inspection.
pub async fn load_git_branch_diff(workspace: &Path, base_ref: &str) -> Result<String, String> {
    let clean_ref = validate_git_ref(base_ref)?;
    let range = format!("{clean_ref}...HEAD");
    let (mut diff, truncated) = run_git_async(
        workspace,
        &["diff", "--stat", "--patch", &range],
        MAX_GIT_DIFF_BYTES,
        GIT_CMD_TIMEOUT,
    )
    .await?;
    if truncated {
        append_diff_truncation_marker(&mut diff);
    }
    Ok(diff)
}

/// Detect the repository's default base branch via `origin/HEAD`, falling back to local `main`/`master`.
pub async fn detect_default_base_branch(workspace: &Path) -> Option<String> {
    if let Ok((raw, _)) = run_git_async(
        workspace,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
        4096,
        GIT_CMD_TIMEOUT,
    )
    .await
    {
        let trimmed = raw.trim();
        let branch = trimmed.strip_prefix("origin/").unwrap_or(trimmed).trim();
        if !branch.is_empty() && branch != "HEAD" {
            return Some(branch.to_owned());
        }
    }

    for candidate in ["main", "master"] {
        let ref_name = format!("refs/heads/{candidate}");
        if run_git_async(
            workspace,
            &["rev-parse", "--verify", "--quiet", &ref_name],
            256,
            GIT_CMD_TIMEOUT,
        )
        .await
        .is_ok()
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// Stage a single workspace-relative path and return an updated local [`GitOverviewView`].
pub async fn stage_file(workspace: &Path, path: &str) -> Result<GitOverviewView, String> {
    let rel = validate_relative_git_path(path)?;
    let _ = run_git_async(workspace, &["add", "--", &rel], 4096, GIT_CMD_TIMEOUT).await?;
    Ok(local_overview(workspace).await)
}

/// Unstage a single workspace-relative path and return an updated local [`GitOverviewView`].
pub async fn unstage_file(workspace: &Path, path: &str) -> Result<GitOverviewView, String> {
    let rel = validate_relative_git_path(path)?;
    if run_git_async(
        workspace,
        &["restore", "--staged", "--", &rel],
        4096,
        GIT_CMD_TIMEOUT,
    )
    .await
    .is_err()
    {
        let _ = run_git_async(
            workspace,
            &["rm", "--cached", "-f", "--", &rel],
            4096,
            GIT_CMD_TIMEOUT,
        )
        .await?;
    }
    Ok(local_overview(workspace).await)
}

/// Stage all working-tree and untracked changes (`git add -A`) and return an updated overview.
pub async fn stage_all(workspace: &Path) -> Result<GitOverviewView, String> {
    let _ = run_git_async(workspace, &["add", "-A"], 4096, GIT_CMD_TIMEOUT).await?;
    Ok(local_overview(workspace).await)
}

/// Unstage all staged index changes and return an updated overview.
pub async fn unstage_all(workspace: &Path) -> Result<GitOverviewView, String> {
    if run_git_async(workspace, &["reset"], 4096, GIT_CMD_TIMEOUT)
        .await
        .is_err()
    {
        let _ = run_git_async(
            workspace,
            &["rm", "--cached", "-r", "-f", "--", "."],
            4096,
            GIT_CMD_TIMEOUT,
        )
        .await?;
    }
    Ok(local_overview(workspace).await)
}

/// Discard unstaged working-tree edits for a tracked file, or remove a verified untracked path.
pub async fn discard_file(workspace: &Path, path: &str) -> Result<GitOverviewView, String> {
    let rel = validate_relative_git_path(path)?;
    let is_untracked = run_git_async(
        workspace,
        &[
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
            "--",
            &rel,
        ],
        MAX_GIT_STATUS_BYTES,
        GIT_CMD_TIMEOUT,
    )
    .await
    .is_ok_and(|(out, _)| !out.trim().is_empty());

    if is_untracked {
        let ws = workspace.to_path_buf();
        let rel_owned = rel.clone();
        tokio::task::spawn_blocking(move || remove_untracked_path_safely(&ws, &rel_owned))
            .await
            .map_err(|err| format!("discard untracked task failed: {err}"))??;
    } else if run_git_async(
        workspace,
        &["restore", "--worktree", "--", &rel],
        4096,
        GIT_CMD_TIMEOUT,
    )
    .await
    .is_err()
    {
        let _ = run_git_async(workspace, &["checkout", "--", &rel], 4096, GIT_CMD_TIMEOUT).await?;
    }
    Ok(local_overview(workspace).await)
}

/// Commit staged changes with `message` and return an updated local [`GitOverviewView`].
pub async fn commit(workspace: &Path, message: &str) -> Result<GitOverviewView, String> {
    let clean = message.trim();
    if clean.is_empty() {
        return Err("Commit message must not be empty.".to_owned());
    }
    let _ = run_git_async(
        workspace,
        &["commit", "-m", clean],
        64 * 1024,
        GIT_CMD_TIMEOUT,
    )
    .await?;
    Ok(local_overview(workspace).await)
}

/// Push the active branch to its upstream remote (setting `origin/<branch>` upstream if absent).
pub async fn push(workspace: &Path) -> Result<GitOverviewView, String> {
    match run_git_async(workspace, &["push"], 64 * 1024, GIT_PUSH_TIMEOUT).await {
        Ok(_) => Ok(local_overview(workspace).await),
        Err(first_err) => {
            let lower = first_err.to_ascii_lowercase();
            if lower.contains("has no upstream branch")
                || lower.contains("no upstream configured")
                || lower.contains("set-upstream")
            {
                let (branch_raw, _) = run_git_async(
                    workspace,
                    &["symbolic-ref", "--short", "HEAD"],
                    256,
                    GIT_CMD_TIMEOUT,
                )
                .await
                .map_err(|_| first_err.clone())?;
                let branch = validate_git_ref(branch_raw.trim())?;
                let _ = run_git_async(
                    workspace,
                    &["push", "-u", "origin", &branch],
                    64 * 1024,
                    GIT_PUSH_TIMEOUT,
                )
                .await?;
                Ok(local_overview(workspace).await)
            } else {
                Err(first_err)
            }
        }
    }
}

/// Build an AI code-review prompt targeting a specific commit SHA with optional focus instructions.
pub async fn prepare_commit_review_prompt(
    workspace: &Path,
    sha: &str,
    instructions: Option<&str>,
) -> Result<String, String> {
    let clean_ref = validate_git_ref(sha)?;
    build_code_review_prompt(workspace, ReviewScope::Commit(clean_ref), instructions).await
}

/// Create a GitHub pull request using `gh pr create` and return the created PR URL on success.
pub async fn create_github_pr(
    workspace: &Path,
    title: &str,
    body: &str,
    base: Option<&str>,
    draft: bool,
) -> Result<String, String> {
    let clean_title = title.trim();
    if clean_title.is_empty() {
        return Err("Pull request title must not be empty.".to_owned());
    }
    let clean_base = base
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(validate_git_ref)
        .transpose()?;

    let mut cmd = Command::new(resolve_gh_program());
    cmd.args(["pr", "create", "--title", clean_title, "--body", body]);
    if let Some(base_ref) = clean_base.as_deref() {
        cmd.args(["--base", base_ref]);
    }
    if draft {
        cmd.arg("--draft");
    }
    cmd.current_dir(workspace)
        .stdin(Stdio::null())
        .env("GH_PROMPT_DISABLED", "1")
        .kill_on_drop(true);

    let output = tokio::time::timeout(GH_CREATE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "Timed out waiting for `gh pr create`.".to_owned())?
        .map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                "GitHub CLI (`gh`) is not installed.".to_owned()
            } else {
                format!("Failed to launch `gh`: {err}")
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("gh pr create exited with {}", output.status)
        };
        return Err(detail);
    }

    let url = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(if url.is_empty() {
        "Pull request created.".to_owned()
    } else {
        url
    })
}

/// Build a structured AI code-review prompt for `scope` reusing [`prepare_review_prompt`].
pub async fn build_code_review_prompt(
    workspace: &Path,
    scope: ReviewScope,
    instructions: Option<&str>,
) -> Result<String, String> {
    let ws = workspace.to_path_buf();
    let extra = instructions.unwrap_or_default().to_owned();
    tokio::task::spawn_blocking(move || match scope {
        ReviewScope::Uncommitted => {
            prepare_review_prompt(&ws, true, None, None, &extra, str::to_owned)
        }
        ReviewScope::BaseBranch(base) => {
            let trimmed = base.trim();
            prepare_review_prompt(&ws, false, Some(trimmed), None, &extra, str::to_owned)
        }
        ReviewScope::Commit(sha) => {
            let trimmed = sha.trim();
            prepare_review_prompt(&ws, false, None, Some(trimmed), &extra, str::to_owned)
        }
    })
    .await
    .map_err(|err| format!("code review prompt task failed: {err}"))?
    .map_err(|err| err.to_string())
}

/// Use Git's normal checkout safety checks, including local edits and worktree locks.
pub(crate) async fn switch_local_branch(
    workspace: &Path,
    name: String,
    create: bool,
) -> Result<GitOverviewView, String> {
    let trimmed = name.trim();
    if matches!(trimmed, "" | "HEAD" | "@") || trimmed.starts_with('-') {
        return Err("Enter a valid local branch name.".to_owned());
    }
    let full_ref = format!("refs/heads/{trimmed}");
    if run_git_async(
        workspace,
        &["check-ref-format", &full_ref],
        256,
        GIT_CMD_TIMEOUT,
    )
    .await
    .is_err()
    {
        return Err("Enter a valid local branch name.".to_owned());
    }
    if create {
        let _ = run_git_async(workspace, &["switch", "-c", trimmed], 4096, GIT_CMD_TIMEOUT).await?;
    } else {
        let _ = run_git_async(
            workspace,
            &["switch", "--no-guess", "--", trimmed],
            4096,
            GIT_CMD_TIMEOUT,
        )
        .await?;
    }
    Ok(local_overview(workspace).await)
}

pub(crate) async fn local_overview(workspace: &Path) -> GitOverviewView {
    let is_repo = run_git_async(
        workspace,
        &["rev-parse", "--is-inside-work-tree"],
        256,
        GIT_CMD_TIMEOUT,
    )
    .await
    .is_ok_and(|(out, _)| out.trim() == "true");
    if !is_repo {
        return GitOverviewView::default();
    }

    let limit = MAX_RECENT_COMMITS.to_string();
    let log_args = [
        "log",
        "-n",
        limit.as_str(),
        "--pretty=format:%H%x1f%h%x1f%s%x1f%an%x1f%ar",
    ];
    let (status_res, branches_res, log_res) = tokio::join!(
        run_git_async(
            workspace,
            &[
                "-c",
                "core.quotePath=false",
                "status",
                "--porcelain=v2",
                "--branch",
                "-unormal",
            ],
            MAX_GIT_STATUS_BYTES,
            GIT_CMD_TIMEOUT,
        ),
        run_git_async(
            workspace,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:strip=2)",
                "refs/heads/",
            ],
            MAX_GIT_STATUS_BYTES,
            GIT_CMD_TIMEOUT,
        ),
        run_git_async(workspace, &log_args, MAX_GIT_STATUS_BYTES, GIT_CMD_TIMEOUT),
    );

    let mut overview = GitOverviewView {
        is_git_repo: true,
        pr_state: GhPrState::Loading,
        ..GitOverviewView::default()
    };

    if let Ok((status_raw, _)) = status_res {
        parse_porcelain_v2(&status_raw, &mut overview);
        if overview.files.len() > MAX_OVERVIEW_FILES {
            overview.files.truncate(MAX_OVERVIEW_FILES);
        }
    }

    if let Ok((names, _)) = branches_res {
        let mut branches: Vec<String> = names
            .lines()
            .filter(|line| !line.is_empty())
            .take(MAX_OVERVIEW_BRANCHES)
            .map(str::to_owned)
            .collect();
        if let Some(current) = overview.branch.as_ref()
            && !current.starts_with("HEAD (")
            && !branches.contains(current)
            && names.lines().any(|line| line == current)
        {
            if branches.len() >= MAX_OVERVIEW_BRANCHES {
                let _ = branches.pop();
            }
            branches.insert(0, current.clone());
        }
        overview.branches = branches;
    }

    if let Ok((log_raw, _)) = log_res {
        overview.commits = parse_git_log(&log_raw);
    }

    overview
}

fn append_diff_truncation_marker(diff: &mut String) {
    if !diff.ends_with('\n') && !diff.is_empty() {
        diff.push('\n');
    }
    let _ = writeln!(
        diff,
        "... [diff truncated at {} KiB]",
        MAX_GIT_DIFF_BYTES / 1024
    );
}

fn utf8_lossy_bounded(bytes: &[u8], truncated: bool) -> String {
    if !truncated {
        return String::from_utf8_lossy(bytes).into_owned();
    }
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

async fn run_git_async(
    workspace: &Path,
    args: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<(String, bool), String> {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks");
    if let [sub @ ("show" | "diff"), rest @ ..] = args {
        cmd.args([*sub, "--no-ext-diff", "--no-textconv"])
            .args(rest);
    } else {
        cmd.args(args);
    }
    cmd.current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to invoke git: {err}"))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture git stdout".to_owned())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "failed to capture git stderr".to_owned())?;

    let io_and_wait = async {
        let read_stdout = async {
            let cap = max_bytes.saturating_add(1);
            let mut buf = Vec::with_capacity(cap.min(64 * 1024));
            let mut chunk = vec![0u8; 8192];
            while buf.len() < cap {
                let want = (cap - buf.len()).min(chunk.len());
                match stdout.read(&mut chunk[..want]).await {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let truncated = buf.len() > max_bytes;
            if truncated {
                buf.truncate(max_bytes);
            }
            drop(stdout);
            (buf, truncated)
        };

        let read_stderr = async {
            let mut buf = Vec::new();
            let _ = (&mut stderr)
                .take(MAX_GIT_STDERR_BYTES as u64)
                .read_to_end(&mut buf)
                .await;
            buf
        };

        let ((out_buf, truncated), err_buf) = tokio::join!(read_stdout, read_stderr);
        let status = if truncated {
            let _ = child.kill().await;
            child.wait().await.ok()
        } else {
            child.wait().await.ok()
        };
        (out_buf, truncated, err_buf, status)
    };

    let Ok((out_buf, truncated, err_buf, status)) =
        tokio::time::timeout(timeout, io_and_wait).await
    else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(format!(
            "git {} timed out after {}s",
            args.join(" "),
            timeout.as_secs()
        ));
    };

    if !truncated && !status.is_some_and(|st| st.success()) {
        let err_msg = String::from_utf8_lossy(&err_buf);
        return Err(format!("git {} failed: {}", args.join(" "), err_msg.trim()));
    }

    Ok((utf8_lossy_bounded(&out_buf, truncated), truncated))
}

/// Pure parser for `git status --porcelain=v2 --branch` output.
pub(crate) fn parse_porcelain_v2(raw: &str, overview: &mut GitOverviewView) {
    let mut head_oid: Option<String> = None;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("# branch.oid ") {
            let trimmed = rest.trim();
            if trimmed != "(initial)" && !trimmed.is_empty() {
                head_oid = Some(trimmed.chars().take(8).collect());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.head ") {
            let head = rest.trim();
            if head == "(detached)" {
                overview.branch = Some(match &head_oid {
                    Some(short) => format!("HEAD ({short})"),
                    None => "HEAD (detached)".to_owned(),
                });
            } else if !head.is_empty() {
                overview.branch = Some(head.to_owned());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            let up = rest.trim();
            if !up.is_empty() {
                overview.upstream = Some(up.to_owned());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            let mut parts = rest.split_whitespace();
            if let Some(a) = parts.next().and_then(|s| s.strip_prefix('+')) {
                overview.ahead = a.parse::<usize>().unwrap_or(0);
            }
            if let Some(b) = parts.next().and_then(|s| s.strip_prefix('-')) {
                overview.behind = b.parse::<usize>().unwrap_or(0);
            }
        } else if let Some(rest) = line.strip_prefix("1 ") {
            if let Some((xy, path)) = parse_porcelain_ordinary(rest) {
                push_xy_entries(xy, path, &mut overview.files);
            }
        } else if let Some(rest) = line.strip_prefix("2 ") {
            if let Some((xy, path)) = parse_porcelain_renamed(rest) {
                push_xy_entries(xy, path, &mut overview.files);
            }
        } else if let Some(rest) = line.strip_prefix("u ") {
            if let Some((xy, path)) = parse_porcelain_unmerged(rest) {
                overview.files.push(GitFileEntry {
                    path: path.to_owned(),
                    code: xy.to_owned(),
                    kind: GitFileChangeKind::Unmerged,
                    staged: false,
                    untracked: false,
                });
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            let clean = path.trim_end_matches(['\r', '\n']);
            if !clean.is_empty() {
                overview.files.push(GitFileEntry {
                    path: clean.to_owned(),
                    code: "??".to_owned(),
                    kind: GitFileChangeKind::Untracked,
                    staged: false,
                    untracked: true,
                });
            }
        }
    }
}

fn parse_porcelain_ordinary(rest: &str) -> Option<(&str, &str)> {
    // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
    // After stripping "1 ", there are 7 space-delimited metadata fields before <path>.
    let mut parts = rest.splitn(8, ' ');
    let xy = parts.next()?;
    for _ in 0..6 {
        let _ = parts.next()?;
    }
    let path = parts.next()?;
    (!path.is_empty()).then_some((xy, path))
}

fn parse_porcelain_renamed(rest: &str) -> Option<(&str, &str)> {
    // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path><tab><origPath>
    // After stripping "2 ", there are 8 space-delimited metadata fields before <path>\t<origPath>.
    let mut parts = rest.splitn(9, ' ');
    let xy = parts.next()?;
    for _ in 0..7 {
        let _ = parts.next()?;
    }
    let paths = parts.next()?;
    let path = paths.split('\t').next().unwrap_or(paths);
    (!path.is_empty()).then_some((xy, path))
}

fn parse_porcelain_unmerged(rest: &str) -> Option<(&str, &str)> {
    // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>
    // After stripping "u ", there are 9 space-delimited metadata fields before <path>.
    let mut parts = rest.splitn(10, ' ');
    let xy = parts.next()?;
    for _ in 0..8 {
        let _ = parts.next()?;
    }
    let path = parts.next()?;
    (!path.is_empty()).then_some((xy, path))
}

fn push_xy_entries(xy: &str, path: &str, out: &mut Vec<GitFileEntry>) {
    let mut chars = xy.chars();
    let idx = chars.next().unwrap_or('.');
    let wt = chars.next().unwrap_or('.');

    if idx != '.' {
        out.push(GitFileEntry {
            path: path.to_owned(),
            code: format!("{idx} "),
            kind: char_to_change_kind(idx),
            staged: true,
            untracked: false,
        });
    }
    if wt != '.' {
        out.push(GitFileEntry {
            path: path.to_owned(),
            code: format!(" {wt}"),
            kind: char_to_change_kind(wt),
            staged: false,
            untracked: false,
        });
    }
}

const fn char_to_change_kind(ch: char) -> GitFileChangeKind {
    match ch {
        'A' => GitFileChangeKind::Added,
        'D' => GitFileChangeKind::Deleted,
        'R' => GitFileChangeKind::Renamed,
        'C' => GitFileChangeKind::Copied,
        'U' => GitFileChangeKind::Unmerged,
        '?' => GitFileChangeKind::Untracked,
        _ => GitFileChangeKind::Modified,
    }
}

pub(crate) fn parse_git_log(raw: &str) -> Vec<GitCommitEntry> {
    raw.lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            let sha = fields.next()?.trim();
            let short_sha = fields.next()?.trim();
            let subject = fields.next()?.trim();
            let author = fields.next()?.trim();
            let relative_time = fields.next()?.trim();
            if sha.is_empty() {
                return None;
            }
            Some(GitCommitEntry {
                sha: sha.to_owned(),
                short_sha: short_sha.to_owned(),
                subject: subject.to_owned(),
                author: author.to_owned(),
                relative_time: relative_time.to_owned(),
            })
        })
        .collect()
}

fn read_untracked_file_preview_blocking(
    workspace: &Path,
    rel_path: &str,
) -> Result<String, String> {
    let full = workspace.join(rel_path);
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return Ok(String::new());
    };
    if meta.is_symlink() || !meta.is_file() {
        return Ok(String::new());
    }
    let canon_ws = std::fs::canonicalize(workspace)
        .map_err(|err| format!("failed to canonicalize workspace: {err}"))?;
    let canon_full = std::fs::canonicalize(&full)
        .map_err(|err| format!("failed to canonicalize '{rel_path}': {err}"))?;
    if !canon_full.starts_with(&canon_ws) {
        return Err(format!(
            "refusing to read '{rel_path}': resolved path escapes workspace"
        ));
    }

    let file = std::fs::File::open(&canon_full)
        .map_err(|err| format!("failed to read '{rel_path}': {err}"))?;
    let cap = (MAX_UNTRACKED_PREVIEW_BYTES as u64).saturating_add(1);
    let mut bytes = Vec::new();
    file.take(cap)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read '{rel_path}': {err}"))?;
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return Ok(format!(
            "diff --git a/{rel_path} b/{rel_path}\nnew file (untracked binary file, {} bytes)\n",
            meta.len()
        ));
    }
    let truncated = bytes.len() > MAX_UNTRACKED_PREVIEW_BYTES;
    let slice = if truncated {
        &bytes[..MAX_UNTRACKED_PREVIEW_BYTES]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let line_count = text.lines().count();
    let mut out = String::new();
    let _ = writeln!(out, "diff --git a/{rel_path} b/{rel_path}");
    let _ = writeln!(out, "new file (untracked)");
    let _ = writeln!(out, "--- /dev/null");
    let _ = writeln!(out, "+++ b/{rel_path}");
    let _ = writeln!(out, "@@ -0,0 +1,{line_count} @@");
    for line in text.lines() {
        let _ = writeln!(out, "+{line}");
    }
    if truncated {
        let _ = writeln!(
            out,
            "... [preview truncated at {MAX_UNTRACKED_PREVIEW_BYTES} bytes]"
        );
    }
    Ok(out)
}

fn remove_untracked_path_safely(workspace: &Path, rel_path: &str) -> Result<(), String> {
    let full = workspace.join(rel_path);
    let meta = std::fs::symlink_metadata(&full)
        .map_err(|err| format!("failed to inspect '{rel_path}': {err}"))?;
    let canon_ws = std::fs::canonicalize(workspace)
        .map_err(|err| format!("failed to canonicalize workspace: {err}"))?;
    if meta.is_symlink() {
        let parent = full
            .parent()
            .ok_or_else(|| format!("invalid path '{rel_path}'"))?;
        let canon_parent = std::fs::canonicalize(parent)
            .map_err(|err| format!("failed to canonicalize parent of '{rel_path}': {err}"))?;
        if !canon_parent.starts_with(&canon_ws) {
            return Err(format!(
                "refusing to remove '{rel_path}': path escapes workspace"
            ));
        }
        return std::fs::remove_file(&full)
            .map_err(|err| format!("failed to remove symlink '{rel_path}': {err}"));
    }
    let canon_full = std::fs::canonicalize(&full)
        .map_err(|err| format!("failed to canonicalize '{rel_path}': {err}"))?;
    if !canon_full.starts_with(&canon_ws) || canon_full == canon_ws {
        return Err(format!(
            "refusing to remove '{rel_path}': resolved path escapes workspace"
        ));
    }
    if meta.is_dir() {
        std::fs::remove_dir_all(&canon_full)
            .map_err(|err| format!("failed to remove untracked directory '{rel_path}': {err}"))
    } else {
        std::fs::remove_file(&canon_full)
            .map_err(|err| format!("failed to remove untracked file '{rel_path}': {err}"))
    }
}

pub(crate) async fn query_github_pr_cached(
    workspace: &Path,
    cache: &GhPrCache,
    force: bool,
) -> GhPrState {
    if !force && let Some(cached) = cache.get_fresh().await {
        return cached;
    }
    let state = query_github_pr(workspace).await;
    cache.put(state.clone()).await;
    state
}

pub(crate) async fn query_github_pr(workspace: &Path) -> GhPrState {
    let mut cmd = Command::new(resolve_gh_program());
    cmd.args([
        "pr",
        "view",
        "--json",
        "number,title,state,url,headRefName,baseRefName,isDraft,reviewDecision,statusCheckRollup",
    ])
    .current_dir(workspace)
    .stdin(Stdio::null())
    .env("GH_PROMPT_DISABLED", "1")
    .kill_on_drop(true);

    let output = match tokio::time::timeout(GH_VIEW_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) if err.kind() == ErrorKind::NotFound => return GhPrState::NotInstalled,
        Ok(Err(err)) => return GhPrState::Error(format!("failed to invoke gh: {err}")),
        Err(_) => return GhPrState::Error("timed out querying GitHub PR status".to_owned()),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return classify_gh_error(&stderr);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_gh_pr_json(&stdout) {
        Ok(pr) => GhPrState::Ready(pr),
        Err(err) => GhPrState::Error(err),
    }
}

pub(crate) fn classify_gh_error(stderr: &str) -> GhPrState {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("gh auth login")
        || lower.contains("not logged into any github")
        || lower.contains("to get started with github cli")
        || lower.contains("authentication failed")
    {
        return GhPrState::NotAuthenticated;
    }
    if lower.contains("no pull requests found")
        || lower.contains("no open pull requests")
        || lower.contains("could not resolve to a pullrequest")
    {
        return GhPrState::NoPr;
    }
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        GhPrState::NoPr
    } else {
        GhPrState::Error(trimmed.to_owned())
    }
}

pub(crate) fn parse_gh_pr_json(raw: &str) -> Result<PullRequestView, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|err| format!("invalid gh pr view JSON: {err}"))?;
    let number = val
        .get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing PR number in gh output".to_owned())?;
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let state = val
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("OPEN")
        .to_owned();
    let url = val
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let head_ref = val
        .get("headRefName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let base_ref = val
        .get("baseRefName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let is_draft = val.get("isDraft").and_then(Value::as_bool).unwrap_or(false);
    let review_decision = val
        .get("reviewDecision")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut checks_passed = 0usize;
    let mut checks_failed = 0usize;
    let mut checks_pending = 0usize;
    if let Some(items) = val.get("statusCheckRollup").and_then(Value::as_array) {
        for item in items {
            let conclusion = item
                .get("conclusion")
                .and_then(Value::as_str)
                .map(str::to_ascii_uppercase);
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_ascii_uppercase);
            let ctx_state = item
                .get("state")
                .and_then(Value::as_str)
                .map(str::to_ascii_uppercase);

            if let Some(c) = conclusion.as_deref().filter(|s| !s.is_empty()) {
                match c {
                    "SUCCESS" | "NEUTRAL" | "SKIPPED" => checks_passed += 1,
                    "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED"
                    | "STARTUP_FAILURE" | "STALE" => checks_failed += 1,
                    _ => checks_pending += 1,
                }
            } else if let Some(s) = ctx_state.as_deref().filter(|s| !s.is_empty()) {
                match s {
                    "SUCCESS" => checks_passed += 1,
                    "FAILURE" | "ERROR" => checks_failed += 1,
                    _ => checks_pending += 1,
                }
            } else if status.as_deref() == Some("COMPLETED") {
                checks_passed += 1;
            } else {
                checks_pending += 1;
            }
        }
    }

    Ok(PullRequestView {
        number,
        title,
        state,
        url,
        head_ref,
        base_ref,
        is_draft,
        review_decision,
        checks_passed,
        checks_failed,
        checks_pending,
    })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_gh_program() -> PathBuf {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join("gh");
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    for fallback in ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"] {
        let candidate = Path::new(fallback);
        if is_executable_file(candidate) {
            return candidate.to_path_buf();
        }
    }
    PathBuf::from("gh")
}

fn validate_relative_git_path(path: &str) -> Result<String, String> {
    let cleaned = path.trim_matches(['\r', '\n']);
    if cleaned.trim().is_empty() || cleaned.contains('\0') || cleaned.starts_with(":(") {
        return Err(format!("invalid git path '{cleaned}'"));
    }
    let has_unsafe = Path::new(cleaned).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if has_unsafe {
        return Err(format!(
            "unsafe git path '{cleaned}' (only workspace-relative paths are allowed)"
        ));
    }
    Ok(cleaned.to_owned())
}

fn validate_git_ref(git_ref: &str) -> Result<String, String> {
    let trimmed = git_ref.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains('\0')
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(format!("invalid git ref '{trimmed}'"));
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use std::process::Command as StdCommand;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn parses_porcelain_v2_branch_counts_staged_unstaged_and_untracked() {
        let sample = "\
# branch.oid 0123456789abcdef0123456789abcdef01234567
# branch.head feat/workbench
# branch.upstream origin/feat/workbench
# branch.ab +3 -1
1 MM N... 100644 100644 100644 aaa bbb src/lib.rs
1 A. N... 000000 100644 100644 000 ccc src/new.rs
2 R. N... 100644 100644 100644 ddd eee R100 src/renamed.rs\tsrc/old.rs
? notes.txt
";
        let mut overview = GitOverviewView {
            is_git_repo: true,
            ..GitOverviewView::default()
        };
        parse_porcelain_v2(sample, &mut overview);

        assert_eq!(overview.branch.as_deref(), Some("feat/workbench"));
        assert_eq!(overview.upstream.as_deref(), Some("origin/feat/workbench"));
        assert_eq!(overview.ahead, 3);
        assert_eq!(overview.behind, 1);
        assert_eq!(overview.files.len(), 5);
        assert!(
            overview
                .files
                .iter()
                .any(|f| f.path == "src/lib.rs" && f.staged)
        );
        assert!(
            overview
                .files
                .iter()
                .any(|f| f.path == "src/lib.rs" && !f.staged && !f.untracked)
        );
        assert!(overview.files.iter().any(|f| {
            f.path == "src/renamed.rs" && f.staged && f.kind == GitFileChangeKind::Renamed
        }));
        assert!(
            overview
                .files
                .iter()
                .any(|f| f.path == "notes.txt" && f.untracked)
        );
    }

    #[test]
    fn parses_gh_pr_json_and_classifies_errors() {
        let json = r#"{
            "number": 42,
            "title": "Upgrade desktop workbench",
            "state": "OPEN",
            "url": "https://github.com/org/repo/pull/42",
            "headRefName": "feat/workbench",
            "baseRefName": "main",
            "isDraft": false,
            "reviewDecision": "APPROVED",
            "statusCheckRollup": [
                {"conclusion": "SUCCESS", "status": "COMPLETED"},
                {"conclusion": "FAILURE", "status": "COMPLETED"},
                {"status": "IN_PROGRESS"},
                {"state": "SUCCESS"}
            ]
        }"#;
        let pr = parse_gh_pr_json(json).expect("parse gh json");
        assert_eq!(pr.number, 42);
        assert_eq!(pr.title, "Upgrade desktop workbench");
        assert_eq!(pr.review_decision.as_deref(), Some("APPROVED"));
        assert_eq!(pr.checks_passed, 2);
        assert_eq!(pr.checks_failed, 1);
        assert_eq!(pr.checks_pending, 1);

        assert_eq!(
            classify_gh_error("To get started with GitHub CLI, please run: gh auth login"),
            GhPrState::NotAuthenticated
        );
        assert_eq!(
            classify_gh_error("no pull requests found for branch \"feat/x\""),
            GhPrState::NoPr
        );
    }

    #[tokio::test]
    async fn local_branches_protect_existing_refs_and_unsaved_changes() {
        let dir = tempdir().unwrap();
        let ws = dir.path();
        let file = ws.join("readme");
        let git = |args: &[&str]| medal_app::review::run_git_capture(ws, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "dev@example.com"]);
        git(&["config", "user.name", "Dev"]);
        std::fs::write(&file, "original").unwrap();
        git(&["add", "readme"]);
        git(&["commit", "-qm", "initial"]);
        for invalid in ["-f", "bad..name", "@{-1}", "main"] {
            assert!(switch_local_branch(ws, invalid.into(), true).await.is_err());
        }
        let created = switch_local_branch(ws, "feature/one".into(), true)
            .await
            .unwrap();
        assert_eq!(created.branch.as_deref(), Some("feature/one"));
        assert!(created.branches.contains(&"main".to_owned()));
        std::fs::write(&file, "feature").unwrap();
        git(&["commit", "-qam", "feature"]);
        let switched = switch_local_branch(ws, "main".into(), false).await.unwrap();
        assert_eq!(switched.branch.as_deref(), Some("main"));
        std::fs::write(&file, "keep me").unwrap();
        assert!(
            switch_local_branch(ws, "feature/one".into(), false)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), "keep me");
        assert_eq!(git(&["branch", "--show-current"]).trim(), "main");
    }

    #[tokio::test]
    async fn collects_real_git_repo_overview_diffs_and_review_prompt() {
        let dir = tempdir().expect("tempdir");
        let git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "dev@example.com"]);
        git(&["config", "user.name", "Dev"]);

        std::fs::write(dir.path().join("lib.rs"), "pub fn v() -> i32 { 1 }\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "initial commit"]);

        std::fs::write(dir.path().join("lib.rs"), "pub fn v() -> i32 { 2 }\n").expect("modify");
        std::fs::write(dir.path().join("untracked.txt"), "hello new\n").expect("write untracked");

        let overview = collect_git_overview(dir.path()).await;
        assert!(overview.is_git_repo);
        assert!(overview.branch.is_some());
        assert_eq!(overview.commits.len(), 1);
        assert_eq!(overview.commits[0].subject, "initial commit");
        assert!(
            overview
                .files
                .iter()
                .any(|f| f.path == "lib.rs" && !f.staged)
        );
        assert!(
            overview
                .files
                .iter()
                .any(|f| f.path == "untracked.txt" && f.untracked)
        );

        let file_diff = load_git_file_diff(dir.path(), "lib.rs", false)
            .await
            .expect("unstaged diff");
        assert!(
            file_diff.contains("+pub fn v() -> i32 { 2 }"),
            "{file_diff}"
        );

        let untracked_diff = load_git_file_diff(dir.path(), "untracked.txt", false)
            .await
            .expect("untracked diff");
        assert!(untracked_diff.contains("+hello new"), "{untracked_diff}");

        let commit_diff = load_git_commit_diff(dir.path(), &overview.commits[0].sha)
            .await
            .expect("commit diff");
        assert!(commit_diff.contains("initial commit"), "{commit_diff}");

        let review = build_code_review_prompt(
            dir.path(),
            ReviewScope::Uncommitted,
            Some("focus on correctness"),
        )
        .await
        .expect("review prompt");
        assert!(review.contains("focus on correctness"), "{review}");
        assert!(review.contains("pub fn v() -> i32 { 2 }"), "{review}");

        // Reject unsafe traversal path.
        assert!(
            load_git_file_diff(dir.path(), "../escape", false)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn untracked_preview_handles_cjk_rejects_symlink_escape_and_bounds_large_files() {
        let dir = tempdir().expect("tempdir");
        let outside = tempdir().expect("outside tempdir");
        let outside_secret = outside.path().join("secret.txt");
        std::fs::write(&outside_secret, "TOP_SECRET_VALUE\n").expect("write outside secret");

        let git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "dev@example.com"]);
        git(&["config", "user.name", "Dev"]);
        std::fs::write(dir.path().join("init.txt"), "init\n").expect("write init");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        // 1. Non-ASCII CJK filename must not be octal-escaped in git overview or diff.
        let cjk_name = "中文说明.txt";
        std::fs::write(dir.path().join(cjk_name), "你好世界\n").expect("write cjk");
        let overview = collect_git_overview(dir.path()).await;
        assert!(
            overview
                .files
                .iter()
                .any(|f| f.path == cjk_name && f.untracked),
            "expected unquoted CJK filename in {:?}",
            overview.files
        );
        let cjk_diff = load_git_file_diff(dir.path(), cjk_name, false)
            .await
            .expect("cjk untracked diff");
        assert!(cjk_diff.contains("+你好世界"), "{cjk_diff}");

        // 2. Intermediate directory symlink escaping workspace must be rejected.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("escape_dir"))
                .expect("create dir symlink");
            let escape_res = load_git_file_diff(dir.path(), "escape_dir/secret.txt", false).await;
            assert!(
                escape_res.is_err()
                    || !escape_res
                        .as_ref()
                        .is_ok_and(|s| s.contains("TOP_SECRET_VALUE")),
                "symlink escape must not leak outside file: {escape_res:?}"
            );
        }

        // 3. Large untracked file preview must be bounded instead of reading unbounded bytes.
        let large_name = "large.log";
        let large_body = "x".repeat(MAX_UNTRACKED_PREVIEW_BYTES + 64 * 1024);
        std::fs::write(dir.path().join(large_name), large_body).expect("write large");
        let large_diff = load_git_file_diff(dir.path(), large_name, false)
            .await
            .expect("large untracked diff");
        assert!(large_diff.contains("preview truncated at"), "{large_diff}");
        assert!(large_diff.len() < MAX_UNTRACKED_PREVIEW_BYTES + 4096);
    }

    #[tokio::test]
    async fn stage_unstage_discard_commit_branch_diff_and_default_base_work_end_to_end() {
        let dir = tempdir().expect("tempdir");
        let ws = dir.path();
        let git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(ws)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "dev@example.com"]);
        git(&["config", "user.name", "Dev"]);
        std::fs::write(ws.join("app.rs"), "pub fn v() -> i32 { 1 }\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "initial"]);

        assert_eq!(
            detect_default_base_branch(ws).await.as_deref(),
            Some("main")
        );

        // Switch to a feature branch, modify + create files, exercise stage/unstage/discard/commit.
        let _ = switch_local_branch(ws, "feat/actions".into(), true)
            .await
            .expect("create branch");
        std::fs::write(ws.join("app.rs"), "pub fn v() -> i32 { 2 }\n").expect("edit");
        std::fs::write(ws.join("scratch.txt"), "discard me\n").expect("untracked");

        let after_stage = stage_file(ws, "app.rs").await.expect("stage file");
        assert!(
            after_stage
                .files
                .iter()
                .any(|f| f.path == "app.rs" && f.staged)
        );

        let after_unstage = unstage_file(ws, "app.rs").await.expect("unstage file");
        assert!(
            after_unstage
                .files
                .iter()
                .any(|f| f.path == "app.rs" && !f.staged)
        );

        let after_discard = discard_file(ws, "scratch.txt")
            .await
            .expect("discard untracked");
        assert!(!ws.join("scratch.txt").exists());
        assert!(!after_discard.files.iter().any(|f| f.path == "scratch.txt"));

        let after_stage_all = stage_all(ws).await.expect("stage all");
        assert!(
            after_stage_all
                .files
                .iter()
                .any(|f| f.path == "app.rs" && f.staged)
        );

        let after_commit = commit(ws, "feat: bump v to 2").await.expect("commit");
        assert_eq!(after_commit.files, Vec::new());
        assert_eq!(after_commit.commits[0].subject, "feat: bump v to 2");

        let branch_diff = load_git_branch_diff(ws, "main").await.expect("branch diff");
        assert!(
            branch_diff.contains("+pub fn v() -> i32 { 2 }"),
            "{branch_diff}"
        );

        let commit_review =
            prepare_commit_review_prompt(ws, &after_commit.commits[0].sha, Some("check v"))
                .await
                .expect("commit review prompt");
        assert!(commit_review.contains("check v"), "{commit_review}");
        assert!(
            commit_review.contains("+pub fn v() -> i32 { 2 }"),
            "{commit_review}"
        );
    }

    #[tokio::test]
    async fn tracked_git_diff_is_capped_and_gh_pr_cache_respects_ttl_and_invalidate() {
        let dir = tempdir().expect("tempdir");
        let ws = dir.path();
        let git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(ws)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "dev@example.com"]);
        git(&["config", "user.name", "Dev"]);
        std::fs::write(ws.join("huge.txt"), "start\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(ws.join("huge.txt"), "0123456789abcdef\n".repeat(45_000)).expect("huge");

        let diff = load_git_file_diff(ws, "huge.txt", false)
            .await
            .expect("capped diff");
        assert!(diff.contains("diff truncated at"), "{diff}");
        assert!(diff.len() <= MAX_GIT_DIFF_BYTES + 256);

        let cache = GhPrCache::new();
        cache.put(GhPrState::NoPr).await;
        assert_eq!(cache.get_fresh().await, Some(GhPrState::NoPr));
        cache.invalidate().await;
        assert_eq!(cache.get_fresh().await, None);
    }
}
