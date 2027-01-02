//! Background workspace file indexer (`ignore::WalkBuilder`) and fuzzy scorer for `@path`.

use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use ignore::WalkBuilder;

use crate::runtime::TokioRuntime;
use crate::state::types::WorkspaceFileMatch;

/// Default hard cap on indexed files & directories to keep memory and latency bounded.
pub const DEFAULT_MAX_INDEXED_ENTRIES: usize = 20_000;

/// Default directory traversal depth limit.
const DEFAULT_MAX_DEPTH: usize = 12;

#[derive(Debug, Clone)]
struct IndexedEntry {
    relative_path: String,
    relative_lower: String,
    file_name_lower: String,
    absolute_path: PathBuf,
    is_dir: bool,
}

/// Immutable snapshot of indexed workspace entries supporting fast synchronous fuzzy queries.
#[derive(Debug, Clone)]
pub struct WorkspaceIndex {
    workspace_root: PathBuf,
    entries: Vec<IndexedEntry>,
    truncated: bool,
}

impl WorkspaceIndex {
    /// Construct an empty index rooted at `workspace_root`.
    pub fn empty(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            entries: Vec::new(),
            truncated: false,
        }
    }

    /// Synchronously walk `workspace_root` respecting `.gitignore` and skipping `.git`.
    pub fn scan_blocking(workspace_root: &Path, max_entries: usize) -> Self {
        let root =
            std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
        let cap = max_entries.max(1);

        let walker = WalkBuilder::new(&root)
            .max_depth(Some(DEFAULT_MAX_DEPTH))
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .ignore(true)
            .parents(true)
            .follow_links(false)
            .filter_entry(|entry| entry.file_name() != ".git")
            .build();

        let mut entries = Vec::new();
        let mut truncated = false;

        for result in walker {
            let Ok(dir_entry) = result else {
                continue;
            };
            let path = dir_entry.path();
            if path == root {
                continue;
            }
            let Ok(rel) = path.strip_prefix(&root) else {
                continue;
            };
            let relative_path = normalize_posix_path(rel);
            if relative_path.is_empty() {
                continue;
            }
            let is_dir = dir_entry.file_type().is_some_and(|ft| ft.is_dir());
            let file_name_lower = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(relative_path.as_str())
                .to_ascii_lowercase();
            let relative_lower = relative_path.to_ascii_lowercase();

            entries.push(IndexedEntry {
                relative_path,
                relative_lower,
                file_name_lower,
                absolute_path: path.to_path_buf(),
                is_dir,
            });
            if entries.len() >= cap {
                truncated = true;
                break;
            }
        }

        entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

        Self {
            workspace_root: root,
            entries,
            truncated,
        }
    }

    /// Asynchronously walk `workspace_root` on Tokio's blocking pool.
    pub async fn scan(workspace_root: PathBuf, max_entries: usize) -> Self {
        let fallback_root = workspace_root.clone();
        tokio::task::spawn_blocking(move || Self::scan_blocking(&workspace_root, max_entries))
            .await
            .unwrap_or_else(|_| Self::empty(fallback_root))
    }

    /// Canonicalized root directory of this index.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Number of indexed files and directories.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index contains zero entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether indexing hit the configured entry cap before exhausting the directory tree.
    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Return the top `limit` fuzzy matches for `@path` autocomplete.
    pub fn search(&self, query: &str, limit: usize) -> Vec<WorkspaceFileMatch> {
        if limit == 0 || self.entries.is_empty() {
            return Vec::new();
        }
        let cleaned = normalize_query(query);
        if cleaned.is_empty() {
            let mut shallow: Vec<&IndexedEntry> = self.entries.iter().collect();
            shallow.sort_by(|a, b| {
                let depth_a = a.relative_path.bytes().filter(|&ch| ch == b'/').count();
                let depth_b = b.relative_path.bytes().filter(|&ch| ch == b'/').count();
                depth_a
                    .cmp(&depth_b)
                    .then_with(|| a.is_dir.cmp(&b.is_dir))
                    .then_with(|| a.relative_path.cmp(&b.relative_path))
            });
            return shallow
                .into_iter()
                .take(limit)
                .enumerate()
                .map(|(idx, entry)| {
                    let rank = i32::try_from(idx).unwrap_or(i32::MAX);
                    WorkspaceFileMatch {
                        relative_path: entry.relative_path.clone(),
                        absolute_path: entry.absolute_path.clone(),
                        is_dir: entry.is_dir,
                        score: 1000_i32.saturating_sub(rank),
                    }
                })
                .collect();
        }

        let query_chars: Vec<char> = cleaned.chars().collect();
        let mut matches = Vec::new();

        for entry in &self.entries {
            if let Some(score) = score_entry(&query_chars, &cleaned, entry) {
                matches.push(WorkspaceFileMatch {
                    relative_path: entry.relative_path.clone(),
                    absolute_path: entry.absolute_path.clone(),
                    is_dir: entry.is_dir,
                    score,
                });
            }
        }

        matches.sort_by(|a, b| {
            Reverse(a.score)
                .cmp(&Reverse(b.score))
                .then_with(|| a.is_dir.cmp(&b.is_dir))
                .then_with(|| a.relative_path.len().cmp(&b.relative_path.len()))
                .then_with(|| a.relative_path.cmp(&b.relative_path))
        });
        matches.truncate(limit);
        matches
    }
}

#[derive(Debug)]
struct LiveIndexState {
    index: WorkspaceIndex,
    ready: bool,
}

/// Live handle to a background-indexed workspace file list for lock-free UI autocomplete queries.
#[derive(Debug, Clone)]
pub struct WorkspaceIndexHandle {
    state: Arc<RwLock<LiveIndexState>>,
    max_entries: usize,
}

impl WorkspaceIndexHandle {
    /// Start indexing `workspace_root` in the background using [`DEFAULT_MAX_INDEXED_ENTRIES`].
    ///
    /// The returned receiver emits the final indexed entry count once the scan completes so GPUI
    /// views can trigger `cx.notify()` if an `@path` popover is currently open.
    pub fn spawn(
        rt: &TokioRuntime,
        workspace_root: PathBuf,
    ) -> (Self, async_channel::Receiver<usize>) {
        Self::spawn_with_limit(rt, workspace_root, DEFAULT_MAX_INDEXED_ENTRIES)
    }

    /// Start indexing `workspace_root` in the background with an explicit entry cap.
    pub fn spawn_with_limit(
        rt: &TokioRuntime,
        workspace_root: PathBuf,
        max_entries: usize,
    ) -> (Self, async_channel::Receiver<usize>) {
        let state = Arc::new(RwLock::new(LiveIndexState {
            index: WorkspaceIndex::empty(workspace_root),
            ready: false,
        }));
        let handle = Self { state, max_entries };
        let rx = handle.refresh(rt);
        (handle, rx)
    }

    /// Trigger a fresh background rescan of the workspace directory.
    pub fn refresh(&self, rt: &TokioRuntime) -> async_channel::Receiver<usize> {
        let (tx, rx) = async_channel::bounded(1);
        let state = Arc::clone(&self.state);
        let root = self.workspace_root();
        let cap = self.max_entries;

        drop(rt.spawn_blocking(move || {
            let scanned = WorkspaceIndex::scan_blocking(&root, cap);
            let count = scanned.len();
            let mut guard = state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.index = scanned;
            guard.ready = true;
            drop(guard);
            let _ = tx.send_blocking(count);
        }));
        rx
    }

    /// Return the workspace root directory for this index.
    pub fn workspace_root(&self) -> PathBuf {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.index.workspace_root().to_path_buf()
    }

    /// Whether the initial background scan has finished.
    pub fn is_ready(&self) -> bool {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ready
    }

    /// Whether the most recent scan hit the entry cap.
    pub fn is_truncated(&self) -> bool {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.index.is_truncated()
    }

    /// Number of currently indexed entries.
    pub fn len(&self) -> usize {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.index.len()
    }

    /// Whether the index currently holds zero entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Query the current snapshot synchronously without blocking the UI thread on disk I/O.
    pub fn search(&self, query: &str, limit: usize) -> Vec<WorkspaceFileMatch> {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.index.search(query, limit)
    }
}

/// Pure fuzzy subsequence scorer comparing `query` against a single relative path `candidate`.
///
/// Returns `None` when `query` is not a case-insensitive subsequence of `candidate`.
pub fn fuzzy_match_score(query: &str, candidate: &str) -> Option<i32> {
    let cleaned = normalize_query(query);
    if cleaned.is_empty() {
        return Some(0);
    }
    let query_chars: Vec<char> = cleaned.chars().collect();
    let cand_lower = candidate.to_ascii_lowercase();
    let file_name_lower = cand_lower
        .rsplit('/')
        .next()
        .unwrap_or(cand_lower.as_str())
        .to_owned();
    let entry = IndexedEntry {
        relative_path: candidate.to_owned(),
        relative_lower: cand_lower,
        file_name_lower,
        absolute_path: PathBuf::from(candidate),
        is_dir: candidate.ends_with('/'),
    };
    score_entry(&query_chars, &cleaned, &entry)
}

fn normalize_posix_path(rel: &Path) -> String {
    let mut out = String::new();
    for component in rel.components() {
        let part = component.as_os_str().to_string_lossy();
        if part.is_empty() || part == "." {
            continue;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(&part);
    }
    out
}

fn normalize_query(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('@').trim();
    trimmed.replace('\\', "/").to_ascii_lowercase()
}

fn score_entry(query_chars: &[char], query_lower: &str, entry: &IndexedEntry) -> Option<i32> {
    let path_score = subsequence_score(query_chars, &entry.relative_lower, &entry.relative_path)?;
    let mut total = path_score;

    let stem_lower = entry
        .file_name_lower
        .rsplit_once('.')
        .map_or(entry.file_name_lower.as_str(), |(stem, _)| stem);

    if entry.relative_lower == query_lower {
        total = total.saturating_add(400);
    } else if entry.file_name_lower == query_lower {
        total = total.saturating_add(300);
    } else if stem_lower == query_lower {
        total = total.saturating_add(240);
    } else if entry.file_name_lower.starts_with(query_lower) {
        total = total.saturating_add(160);
    } else if entry.file_name_lower.contains(query_lower) {
        total = total.saturating_add(90);
    }

    // Bonus when the whole query matches inside the basename alone (e.g. `@brg` -> `bridge.rs`).
    if !query_lower.contains('/')
        && let Some(name_score) =
            subsequence_score(query_chars, &entry.file_name_lower, &entry.file_name_lower)
    {
        total = total.saturating_add(name_score / 2 + 40);
    }

    // Mild preference for files over directories on equal match quality.
    if !entry.is_dir {
        total = total.saturating_add(4);
    }

    // Penalize longer paths gently so concise matches surface first.
    let len_penalty = i32::try_from(entry.relative_path.len())
        .unwrap_or(1_000)
        .min(1_000);
    Some(total.saturating_sub(len_penalty))
}

fn subsequence_score(query_chars: &[char], cand_lower: &str, cand_orig: &str) -> Option<i32> {
    if query_chars.is_empty() {
        return Some(0);
    }
    let lower_chars: Vec<char> = cand_lower.chars().collect();
    let orig_chars: Vec<char> = cand_orig.chars().collect();

    let mut q_idx = 0usize;
    let mut prev_match: Option<usize> = None;
    let mut consecutive_run = 0_i32;
    let mut score = 0_i32;

    for (idx, &ch) in lower_chars.iter().enumerate() {
        if ch != query_chars[q_idx] {
            continue;
        }

        score = score.saturating_add(16);

        // Strong bonus for contiguous runs.
        if let Some(prev) = prev_match {
            if idx == prev + 1 {
                consecutive_run = consecutive_run.saturating_add(1);
                score = score.saturating_add(24 + consecutive_run.min(8) * 6);
            } else {
                consecutive_run = 0;
                let gap = i32::try_from(idx.saturating_sub(prev + 1))
                    .unwrap_or(50)
                    .min(50);
                score = score.saturating_sub(gap * 2);
            }
        } else {
            // Reward early first match.
            let leading = i32::try_from(idx).unwrap_or(40).min(40);
            score = score.saturating_sub(leading);
        }

        // Word / path segment / camelCase boundary bonus.
        if idx == 0 {
            score = score.saturating_add(36);
        } else {
            let prev_lower = lower_chars[idx - 1];
            let is_sep = matches!(prev_lower, '/' | '_' | '-' | '.' | ' ');
            let is_camel = orig_chars.get(idx).is_some_and(char::is_ascii_uppercase)
                && orig_chars
                    .get(idx - 1)
                    .is_some_and(char::is_ascii_lowercase);
            if prev_lower == '/' {
                score = score.saturating_add(34);
            } else if is_sep || is_camel {
                score = score.saturating_add(22);
            }
        }

        prev_match = Some(idx);
        q_idx += 1;
        if q_idx == query_chars.len() {
            return Some(score);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn create_file(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(path, "content").expect("write test file");
    }

    #[test]
    fn respects_gitignore_skips_dot_git_and_enforces_entry_cap() {
        let dir = tempdir().expect("create tempdir");
        let root = dir.path();

        // Initialize minimal `.git` directory so `ignore::WalkBuilder` honors `.gitignore`.
        std::fs::create_dir_all(root.join(".git")).expect("create .git");
        create_file(&root.join(".git/HEAD"));
        create_file(&root.join(".git/config"));
        std::fs::write(root.join(".gitignore"), "ignored_dir/\n*.log\n").expect("write .gitignore");

        create_file(&root.join(".medal.toml"));
        create_file(&root.join("src/runtime/bridge.rs"));
        create_file(&root.join("src/runtime/persistence.rs"));
        create_file(&root.join("ignored_dir/secret.txt"));
        create_file(&root.join("debug.log"));

        let index = WorkspaceIndex::scan_blocking(root, DEFAULT_MAX_INDEXED_ENTRIES);
        assert!(!index.is_truncated());

        let paths: Vec<&str> = index
            .entries
            .iter()
            .map(|e| e.relative_path.as_str())
            .collect();
        assert!(paths.contains(&"src/runtime/bridge.rs"));
        assert!(paths.contains(&"src/runtime/persistence.rs"));
        assert!(paths.contains(&".medal.toml"));
        assert!(!paths.iter().any(|p| *p == ".git" || p.starts_with(".git/")));
        assert!(paths.contains(&".gitignore"));
        assert!(!paths.iter().any(|p| p.contains("ignored_dir")));
        assert!(!paths.iter().any(|p| {
            Path::new(p)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
        }));

        // Enforce tight cap.
        let capped = WorkspaceIndex::scan_blocking(root, 2);
        assert_eq!(capped.len(), 2);
        assert!(capped.is_truncated());
    }

    #[test]
    fn fuzzy_scorer_ranks_basename_and_contiguous_matches_highest() {
        let dir = tempdir().expect("create tempdir");
        let root = dir.path();
        create_file(&root.join("src/runtime/bridge.rs"));
        create_file(&root.join("src/build_router_index_data_gen_ext.rs"));
        create_file(&root.join("docs/bridge-notes.md"));
        create_file(&root.join("Cargo.toml"));

        let index = WorkspaceIndex::scan_blocking(root, DEFAULT_MAX_INDEXED_ENTRIES);

        let hits = index.search("@bridge", 5);
        assert_ne!(hits, Vec::new());
        assert_eq!(hits[0].relative_path, "src/runtime/bridge.rs");

        // Subsequence match across path segments.
        let sub = index.search("rtbrg", 5);
        assert!(
            sub.iter()
                .any(|m| m.relative_path == "src/runtime/bridge.rs")
        );

        // Non-matching query returns empty.
        assert_eq!(index.search("zzzz_not_found", 5), Vec::new());

        // Empty query returns shallowest entries first.
        let empty = index.search("", 2);
        assert_eq!(empty.len(), 2);
        assert_eq!(empty[0].relative_path, "Cargo.toml");
    }

    #[test]
    fn fuzzy_match_score_pure_helper_behaves_monotonically() {
        let exact = fuzzy_match_score("bridge.rs", "src/runtime/bridge.rs").expect("exact match");
        let prefix = fuzzy_match_score("bridge", "src/runtime/bridge.rs").expect("prefix match");
        let scattered =
            fuzzy_match_score("bridge", "src/b_r_i_d_g_e_extra.rs").expect("scattered match");
        assert!(exact > prefix);
        assert!(prefix > scattered);
        assert!(fuzzy_match_score("xyz", "src/runtime/bridge.rs").is_none());
    }

    #[test]
    fn workspace_index_handle_scans_in_background_and_notifies() {
        let dir = tempdir().expect("create tempdir");
        create_file(&dir.path().join("src/main.rs"));
        create_file(&dir.path().join("README.md"));

        let rt = TokioRuntime::new().expect("build TokioRuntime");
        rt.handle().block_on(async {
            let (handle, ready_rx) = WorkspaceIndexHandle::spawn(&rt, dir.path().to_path_buf());

            let count = ready_rx.recv().await.expect("receive scan count");
            assert!(count >= 2);
            assert!(handle.is_ready());

            let results = handle.search("main", 5);
            assert_eq!(results[0].relative_path, "src/main.rs");
        });
    }
}
