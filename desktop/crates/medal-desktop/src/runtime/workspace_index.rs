//! Background workspace file indexer (`ignore::WalkBuilder`) and fuzzy scorer for `@path`.

use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    file_name_offset: usize,
    depth: u16,
    is_dir: bool,
}

impl IndexedEntry {
    fn from_relative(relative_path: String, is_dir: bool) -> Self {
        let file_name_offset = relative_path.rfind('/').map_or(0, |pos| pos + 1);
        let depth =
            u16::try_from(relative_path.bytes().filter(|&b| b == b'/').count()).unwrap_or(u16::MAX);
        Self {
            relative_path,
            file_name_offset,
            depth,
            is_dir,
        }
    }

    fn file_name(&self) -> &str {
        &self.relative_path[self.file_name_offset..]
    }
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
        Self::scan_blocking_cancelable(workspace_root, max_entries, || false)
            .unwrap_or_else(|| Self::empty(workspace_root.to_path_buf()))
    }

    fn scan_blocking_cancelable(
        workspace_root: &Path,
        max_entries: usize,
        is_cancelled: impl Fn() -> bool,
    ) -> Option<Self> {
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
        let mut inspected = 0usize;

        for result in walker {
            inspected += 1;
            if inspected.is_multiple_of(128) && is_cancelled() {
                return None;
            }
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

            entries.push(IndexedEntry::from_relative(relative_path, is_dir));
            if entries.len() >= cap {
                truncated = true;
                break;
            }
        }

        if is_cancelled() {
            return None;
        }

        entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

        Some(Self {
            workspace_root: root,
            entries,
            truncated,
        })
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
            let mut ranked: Vec<usize> = (0..self.entries.len()).collect();
            let cmp = |&ia: &usize, &ib: &usize| {
                let a = &self.entries[ia];
                let b = &self.entries[ib];
                a.depth
                    .cmp(&b.depth)
                    .then_with(|| a.is_dir.cmp(&b.is_dir))
                    .then_with(|| a.relative_path.cmp(&b.relative_path))
            };
            if ranked.len() > limit {
                ranked.select_nth_unstable_by(limit, cmp);
                ranked.truncate(limit);
            }
            ranked.sort_by(cmp);
            return ranked
                .into_iter()
                .enumerate()
                .map(|(idx, entry_idx)| {
                    let entry = &self.entries[entry_idx];
                    let rank = i32::try_from(idx).unwrap_or(i32::MAX);
                    WorkspaceFileMatch {
                        relative_path: entry.relative_path.clone(),
                        absolute_path: self.workspace_root.join(&entry.relative_path),
                        is_dir: entry.is_dir,
                        score: 1000_i32.saturating_sub(rank),
                    }
                })
                .collect();
        }

        let query_ascii = cleaned.is_ascii().then_some(cleaned.as_bytes());
        let query_chars: Vec<char> = if query_ascii.is_some() {
            Vec::new()
        } else {
            cleaned.chars().collect()
        };
        let mut candidates: Vec<(i32, usize)> = Vec::new();

        for (idx, entry) in self.entries.iter().enumerate() {
            if let Some(score) = score_entry(query_ascii, &query_chars, &cleaned, entry) {
                candidates.push((score, idx));
            }
        }

        let cmp = |&(sa, ia): &(i32, usize), &(sb, ib): &(i32, usize)| {
            let a = &self.entries[ia];
            let b = &self.entries[ib];
            Reverse(sa)
                .cmp(&Reverse(sb))
                .then_with(|| a.is_dir.cmp(&b.is_dir))
                .then_with(|| a.relative_path.len().cmp(&b.relative_path.len()))
                .then_with(|| a.relative_path.cmp(&b.relative_path))
        };
        if candidates.len() > limit {
            candidates.select_nth_unstable_by(limit, cmp);
            candidates.truncate(limit);
        }
        candidates.sort_by(cmp);

        candidates
            .into_iter()
            .map(|(score, idx)| {
                let entry = &self.entries[idx];
                WorkspaceFileMatch {
                    relative_path: entry.relative_path.clone(),
                    absolute_path: self.workspace_root.join(&entry.relative_path),
                    is_dir: entry.is_dir,
                    score,
                }
            })
            .collect()
    }
}

#[derive(Debug)]
struct LiveIndexState {
    index: WorkspaceIndex,
    ready: bool,
    generation: u64,
}

/// Live handle to a background-indexed workspace file list for lock-free UI autocomplete queries.
#[derive(Debug, Clone)]
pub struct WorkspaceIndexHandle {
    state: Arc<RwLock<LiveIndexState>>,
    next_generation: Arc<AtomicU64>,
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
            generation: 0,
        }));
        let handle = Self {
            state,
            next_generation: Arc::new(AtomicU64::new(0)),
            max_entries,
        };
        let rx = handle.refresh(rt);
        (handle, rx)
    }

    /// Trigger a fresh background rescan of the workspace directory.
    ///
    /// Overlapping rescans carry a monotonic generation guard so an older scan aborts early and
    /// can never overwrite a newer scan's snapshot.
    pub fn refresh(&self, rt: &TokioRuntime) -> async_channel::Receiver<usize> {
        let (tx, rx) = async_channel::bounded(1);
        let state = Arc::clone(&self.state);
        let gen_counter = Arc::clone(&self.next_generation);
        let my_gen = gen_counter.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let root = self.workspace_root();
        let cap = self.max_entries;

        drop(rt.spawn_blocking(move || {
            let Some(scanned) = WorkspaceIndex::scan_blocking_cancelable(&root, cap, || {
                gen_counter.load(Ordering::Acquire) != my_gen
            }) else {
                return;
            };
            let count = scanned.len();
            let mut guard = state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if my_gen < guard.generation || gen_counter.load(Ordering::Acquire) != my_gen {
                return;
            }
            guard.index = scanned;
            guard.ready = true;
            guard.generation = my_gen;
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
    let query_ascii = cleaned.is_ascii().then_some(cleaned.as_bytes());
    let query_chars: Vec<char> = if query_ascii.is_some() {
        Vec::new()
    } else {
        cleaned.chars().collect()
    };
    let entry = IndexedEntry::from_relative(candidate.to_owned(), candidate.ends_with('/'));
    score_entry(query_ascii, &query_chars, &cleaned, &entry)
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

fn ascii_eq_ignore_case(orig: &str, lower: &str) -> bool {
    orig.len() == lower.len()
        && orig
            .bytes()
            .zip(lower.bytes())
            .all(|(a, b)| a.to_ascii_lowercase() == b)
}

fn ascii_starts_with_ignore_case(orig: &str, lower_prefix: &str) -> bool {
    orig.len() >= lower_prefix.len()
        && orig.as_bytes()[..lower_prefix.len()]
            .iter()
            .zip(lower_prefix.bytes())
            .all(|(&a, b)| a.to_ascii_lowercase() == b)
}

fn ascii_contains_ignore_case(orig: &str, lower_needle: &str) -> bool {
    if lower_needle.is_empty() {
        return true;
    }
    let hay = orig.as_bytes();
    let ned = lower_needle.as_bytes();
    if ned.len() > hay.len() {
        return false;
    }
    hay.windows(ned.len()).any(|win| {
        win.iter()
            .zip(ned)
            .all(|(&h, &n)| h.to_ascii_lowercase() == n)
    })
}

fn score_entry(
    query_ascii: Option<&[u8]>,
    query_chars: &[char],
    query_lower: &str,
    entry: &IndexedEntry,
) -> Option<i32> {
    let path_score = subsequence_score_zero_alloc(query_ascii, query_chars, &entry.relative_path)?;
    let mut total = path_score;

    let file_name = entry.file_name();
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _)| stem);

    if entry.relative_path.is_ascii() && query_ascii.is_some() {
        if ascii_eq_ignore_case(&entry.relative_path, query_lower) {
            total = total.saturating_add(400);
        } else if ascii_eq_ignore_case(file_name, query_lower) {
            total = total.saturating_add(300);
        } else if ascii_eq_ignore_case(stem, query_lower) {
            total = total.saturating_add(240);
        } else if ascii_starts_with_ignore_case(file_name, query_lower) {
            total = total.saturating_add(160);
        } else if ascii_contains_ignore_case(file_name, query_lower) {
            total = total.saturating_add(90);
        }
    } else {
        let rel_lower = entry.relative_path.to_ascii_lowercase();
        let name_lower = file_name.to_ascii_lowercase();
        let stem_lower = stem.to_ascii_lowercase();
        if rel_lower == query_lower {
            total = total.saturating_add(400);
        } else if name_lower == query_lower {
            total = total.saturating_add(300);
        } else if stem_lower == query_lower {
            total = total.saturating_add(240);
        } else if name_lower.starts_with(query_lower) {
            total = total.saturating_add(160);
        } else if name_lower.contains(query_lower) {
            total = total.saturating_add(90);
        }
    }

    // Bonus when the whole query matches inside the basename alone (e.g. `@brg` -> `bridge.rs`).
    if !query_lower.contains('/')
        && let Some(name_score) = subsequence_score_zero_alloc(query_ascii, query_chars, file_name)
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

fn subsequence_score_zero_alloc(
    query_ascii: Option<&[u8]>,
    query_chars: &[char],
    cand_orig: &str,
) -> Option<i32> {
    if let Some(q_bytes) = query_ascii
        && cand_orig.is_ascii()
    {
        return subsequence_score_ascii(q_bytes, cand_orig.as_bytes());
    }
    subsequence_score_unicode(query_ascii, query_chars, cand_orig)
}

fn subsequence_score_ascii(query_lower: &[u8], cand_orig: &[u8]) -> Option<i32> {
    if query_lower.is_empty() {
        return Some(0);
    }
    if query_lower.len() > cand_orig.len() {
        return None;
    }

    let mut q_idx = 0usize;
    let mut prev_match: Option<usize> = None;
    let mut consecutive_run = 0_i32;
    let mut score = 0_i32;

    for (idx, &orig_b) in cand_orig.iter().enumerate() {
        let lower_b = orig_b.to_ascii_lowercase();
        if lower_b != query_lower[q_idx] {
            continue;
        }

        score = score.saturating_add(16);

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
            let leading = i32::try_from(idx).unwrap_or(40).min(40);
            score = score.saturating_sub(leading);
        }

        if idx == 0 {
            score = score.saturating_add(36);
        } else {
            let prev_orig = cand_orig[idx - 1];
            let prev_lower = prev_orig.to_ascii_lowercase();
            let is_sep = matches!(prev_lower, b'/' | b'_' | b'-' | b'.' | b' ');
            let is_camel = orig_b.is_ascii_uppercase() && prev_orig.is_ascii_lowercase();
            if prev_lower == b'/' {
                score = score.saturating_add(34);
            } else if is_sep || is_camel {
                score = score.saturating_add(22);
            }
        }

        prev_match = Some(idx);
        q_idx += 1;
        if q_idx == query_lower.len() {
            return Some(score);
        }
    }

    None
}

fn subsequence_score_unicode(
    query_ascii: Option<&[u8]>,
    query_chars: &[char],
    cand_orig: &str,
) -> Option<i32> {
    let q_len = query_ascii.map_or(query_chars.len(), <[u8]>::len);
    if q_len == 0 {
        return Some(0);
    }

    let mut q_idx = 0usize;
    let mut prev_match: Option<usize> = None;
    let mut prev_orig_ch: Option<char> = None;
    let mut consecutive_run = 0_i32;
    let mut score = 0_i32;

    for (idx, orig_ch) in cand_orig.chars().enumerate() {
        let lower_ch = orig_ch.to_ascii_lowercase();
        let target = match query_ascii {
            Some(bytes) => char::from(bytes[q_idx]),
            None => query_chars[q_idx],
        };
        if lower_ch == target {
            score = score.saturating_add(16);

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
                let leading = i32::try_from(idx).unwrap_or(40).min(40);
                score = score.saturating_sub(leading);
            }

            if idx == 0 {
                score = score.saturating_add(36);
            } else if let Some(prev_ch) = prev_orig_ch {
                let prev_lower = prev_ch.to_ascii_lowercase();
                let is_sep = matches!(prev_lower, '/' | '_' | '-' | '.' | ' ');
                let is_camel = orig_ch.is_ascii_uppercase() && prev_ch.is_ascii_lowercase();
                if prev_lower == '/' {
                    score = score.saturating_add(34);
                } else if is_sep || is_camel {
                    score = score.saturating_add(22);
                }
            }

            prev_match = Some(idx);
            q_idx += 1;
            if q_idx == q_len {
                return Some(score);
            }
        }
        prev_orig_ch = Some(orig_ch);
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

            // Add a new file and trigger overlapping refreshes; generation guard must keep the
            // latest scan result cleanly.
            create_file(&dir.path().join("src/newest_module.rs"));
            let _stale_rx = handle.refresh(&rt);
            let latest_rx = handle.refresh(&rt);
            let latest_count = latest_rx.recv().await.expect("receive latest scan count");
            assert!(latest_count >= 3);
            let fresh = handle.search("newest_module", 5);
            assert_eq!(fresh[0].relative_path, "src/newest_module.rs");
        });
    }
}
