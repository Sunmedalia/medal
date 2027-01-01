//! `edit_file` 工具：支持 3 级保守匹配（精确 -> 行尾归一化 -> 行尾空白容错）、陈旧检测与原子写盘的局部编辑工具。

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::file_tracker::FileReadTracker;
use crate::util::{
    MAX_EDIT_FILE_BYTES, map_sandbox_err, read_regular_file_bounded, with_unified_diff,
};

/// Strongly-typed arguments for `edit_file`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditFileArgs {
    /// Target file path inside the workspace.
    pub path: String,
    /// Exact text snippet to replace (must be non-empty and unique unless `replace_all` is true).
    pub old_text: String,
    /// Replacement text snippet (must differ from `old_text`).
    pub new_text: String,
    /// Replace every occurrence of `old_text` in the file (default: false).
    #[serde(default)]
    pub replace_all: Option<bool>,
}

/// 匹配命中的保守级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MatchTier {
    Exact,
    LineEndingNormalized,
    TrailingWhitespaceNormalized,
}

impl MatchTier {
    pub(crate) const fn note(self) -> &'static str {
        match self {
            Self::Exact => "",
            Self::LineEndingNormalized => " (matched with CRLF/LF normalization)",
            Self::TrailingWhitespaceNormalized => " (matched ignoring trailing whitespace)",
        }
    }
}

/// 单步内存编辑应用后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppliedEdit {
    pub(crate) updated: String,
    pub(crate) replacements: usize,
    pub(crate) tier: MatchTier,
}

/// 串行局部文本编辑工具（`edit_file`）。
#[derive(Debug, Clone, Default)]
pub struct EditFileTool {
    tracker: Option<Arc<FileReadTracker>>,
}

impl EditFileTool {
    /// 注入会话级 [`FileReadTracker`] 以启用陈旧文件检测与写后快照刷新。
    #[must_use]
    pub fn with_tracker(tracker: Arc<FileReadTracker>) -> Self {
        Self {
            tracker: Some(tracker),
        }
    }
}

#[async_trait]
impl TypedTool for EditFileTool {
    type Args = EditFileArgs;

    fn name(&self) -> &'static str {
        "edit_file"
    }

    fn description(&self) -> &'static str {
        "Replace an exact text occurrence in a workspace file atomically and return a unified diff. Prefer multi_edit when making multiple changes to the same file."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::FsWrite
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        let sandbox = Arc::clone(&ctx.sandbox);
        let req_path = args.path.clone();
        let (safe_path, meta, raw_bytes) = tokio::task::spawn_blocking(move || {
            // 先校验写权限（拦截 spill_dir 等只读根），再通过安全 FD 打开并做 fstat + 大小上限读取
            let write_safe = sandbox
                .validate_path(Path::new(&req_path), PathAccess::Write)
                .map_err(|err| map_sandbox_err(&err))?;
            let (_, file) = sandbox
                .open_file_read(Path::new(&req_path))
                .map_err(|err| map_sandbox_err(&err))?;
            let (meta, bytes) =
                read_regular_file_bounded(file, &req_path, MAX_EDIT_FILE_BYTES, "for editing")?;
            Ok::<_, ToolError>((write_safe, meta, bytes))
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("edit_file read task panicked: {err}"),
        })??;

        if let Some(tracker) = &self.tracker {
            tracker.check_editable_with_content(&safe_path, &args.path, &meta, &raw_bytes)?;
        }

        let original = String::from_utf8(raw_bytes).map_err(|err| ToolError::ExecutionFailed {
            message: format!("failed to read '{}' as UTF-8 for editing: {err}", args.path),
        })?;

        let applied = apply_single_edit(
            &original,
            &args.old_text,
            &args.new_text,
            args.replace_all.unwrap_or(false),
            &args.path,
        )?;

        let sandbox = Arc::clone(&ctx.sandbox);
        let write_path = args.path.clone();
        let tracker = self.tracker.clone();
        let (written_path, applied, original) = tokio::task::spawn_blocking(move || {
            if let Some(tracker) = tracker {
                tracker.capture(
                    &ctx,
                    &safe_path,
                    Some(original.as_bytes()),
                    applied.updated.as_bytes(),
                )?;
            }
            sandbox
                .write_file_atomic(Path::new(&write_path), applied.updated.as_bytes())
                .map(|path| (path, applied, original))
                .map_err(|err| map_sandbox_err(&err))
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("edit_file write task panicked: {err}"),
        })??;

        if let Some(tracker) = &self.tracker
            && let Ok(new_meta) = tokio::fs::metadata(&written_path).await
        {
            tracker.record_with_content(&written_path, &new_meta, applied.updated.as_bytes());
        }

        let summary = format!(
            "applied {} edit(s) to '{}'{}:\n",
            applied.replacements,
            args.path,
            applied.tier.note()
        );
        Ok(ToolOutput::text(with_unified_diff(
            summary,
            &args.path,
            &original,
            &applied.updated,
        )))
    }
}

/// 纯函数单步编辑引擎（供 `edit_file` 与 `multi_edit` 共用）。
pub(crate) fn apply_single_edit(
    original: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    display_path: &str,
) -> Result<AppliedEdit, ToolError> {
    edit_into(
        original,
        old_text,
        new_text,
        replace_all,
        display_path,
        String::new(),
    )
}

/// 批量编辑交替使用当前输入和上一步腾出的输出缓冲区。
pub(crate) fn edit_into(
    original: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    display_path: &str,
    mut output: String,
) -> Result<AppliedEdit, ToolError> {
    if old_text.is_empty() {
        return Err(ToolError::InvalidInput {
            message: "old_text must not be empty".to_owned(),
        });
    }
    if old_text == new_text {
        return Err(ToolError::InvalidInput {
            message: "old_text and new_text are identical; no edit needed".to_owned(),
        });
    }
    output.clear();
    let mut exact = original.match_indices(old_text);
    if let Some((start, text)) = exact.next() {
        let ranges = exact.map(|(i, text)| i..i + text.len());
        return replace_ranges(
            original,
            (start..start + text.len(), ranges),
            new_text,
            MatchTier::Exact,
            replace_all,
            display_path,
            output,
        );
    }

    let orig_uses_crlf = original.contains("\r\n");
    if orig_uses_crlf || old_text.contains("\r\n") {
        let normalized = if orig_uses_crlf {
            std::borrow::Cow::Owned(original.replace("\r\n", "\n"))
        } else {
            std::borrow::Cow::Borrowed(original)
        };
        let old = old_text.replace("\r\n", "\n");
        let mut matches = normalized.match_indices(&old);
        if let Some((start, text)) = matches.next() {
            let new = new_text.replace("\r\n", "\n");
            if old == new {
                return Err(ToolError::InvalidInput {
                    message: "old_text and new_text only differ in line endings; no edit needed"
                        .to_owned(),
                });
            }
            // 匹配边界单调前进。只在越过 CRLF 时加回被省略的一个字节，
            // 边界恰好位于归一化换行之前时仍指向原始 CR。
            let mut breaks = original.match_indices("\r\n").peekable();
            let mut removed = 0;
            let mut source_offset = |pos: usize| {
                while breaks.peek().is_some_and(|&(i, _)| i < pos + removed) {
                    breaks.next();
                    removed += 1;
                }
                pos + removed
            };
            let first = source_offset(start)..source_offset(start + text.len());
            let ranges = matches.map(|(i, text)| source_offset(i)..source_offset(i + text.len()));
            return replace_ranges(
                original,
                (first, ranges),
                &new,
                MatchTier::LineEndingNormalized,
                replace_all,
                display_path,
                output,
            );
        }
    }
    if !replace_all
        && let Some(edit) = try_trailing_whitespace_match(
            original,
            old_text,
            new_text,
            orig_uses_crlf,
            display_path,
            output,
        )?
    {
        return Ok(edit);
    }
    Err(not_found_error(original, old_text, display_path))
}

fn replace_ranges(
    original: &str,
    (first, mut ranges): (
        std::ops::Range<usize>,
        impl Iterator<Item = std::ops::Range<usize>>,
    ),
    new_text: &str,
    tier: MatchTier,
    replace_all: bool,
    display_path: &str,
    mut updated: String,
) -> Result<AppliedEdit, ToolError> {
    if !replace_all && let Some(second) = ranges.next() {
        // 保留准确命中总数，但只为错误消息计算前十个行号。
        let mut lines = Vec::with_capacity(10);
        let mut pos = 0;
        let mut line = 1;
        let count = [first, second]
            .into_iter()
            .chain(ranges)
            .inspect(|r| {
                if lines.len() < 10 {
                    line += original[pos..r.start]
                        .bytes()
                        .filter(|&b| b == b'\n')
                        .count();
                    lines.push(line.to_string());
                    pos = r.start;
                }
            })
            .count();
        return Err(ambiguity_error(count, &lines, display_path, false));
    }
    let auto = tier == MatchTier::LineEndingNormalized
        || (!original[first.clone()].contains('\n') && !new_text.contains("\r\n"));
    let crlf_new = (auto && new_text.contains('\n') && original.contains("\r\n"))
        .then(|| new_text.replace('\n', "\r\n"));
    let mut line_end = 0;
    let mut crlf = false;
    let mut prev = 0;
    let mut replacements = 0;
    updated.reserve(original.len());
    for range in std::iter::once(first).chain(ranges) {
        updated.push_str(&original[prev..range.start]);
        if let Some(win) = &crlf_new {
            let matched = &original[range.clone()];
            if matched.contains('\n') {
                crlf = matched.contains("\r\n");
            } else if range.end > line_end {
                // 单行内多次替换共用行尾位置，末行无换行则继承前一行。
                let next = original[range.end..].find('\n').map(|i| range.end + i);
                line_end = next.unwrap_or(original.len());
                crlf = next
                    .or_else(|| original[..range.start].rfind('\n'))
                    .is_some_and(|i| i > 0 && original.as_bytes()[i - 1] == b'\r');
            }
            updated.push_str(if crlf { win } else { new_text });
        } else {
            updated.push_str(new_text);
        }
        prev = range.end;
        replacements += 1;
    }
    updated.push_str(&original[prev..]);
    finish_edit(original, updated, replacements, tier)
}

fn finish_edit(
    original: &str,
    updated: String,
    replacements: usize,
    tier: MatchTier,
) -> Result<AppliedEdit, ToolError> {
    if updated == original {
        return Err(ToolError::InvalidInput {
            message: "old_text and new_text produced no effective change".to_owned(),
        });
    }
    Ok(AppliedEdit {
        updated,
        replacements,
        tier,
    })
}

// KMP 的前缀回退只依赖模式行。正文按行流式读取，不建立全文件行表。
fn advance_prefix(needle: &[&str], prefix: &[usize], mut matched: usize, line: &str) -> usize {
    while matched > 0 && needle[matched] != line {
        matched = prefix[matched - 1];
    }
    matched + usize::from(needle[matched] == line)
}

fn try_trailing_whitespace_match(
    original: &str,
    old_text: &str,
    new_text: &str,
    orig_uses_crlf: bool,
    display_path: &str,
    mut updated: String,
) -> Result<Option<AppliedEdit>, ToolError> {
    let needle: Vec<_> = old_text.lines().map(str::trim_end).collect();
    if needle.is_empty() {
        return Ok(None);
    }
    let mut prefix = vec![0; needle.len()];
    for i in 1..needle.len() {
        prefix[i] = advance_prefix(&needle, &prefix, prefix[i - 1], needle[i]);
    }
    let mut matched = 0;
    let mut count = 0;
    let mut starts = Vec::new();
    for (i, line) in original.lines().enumerate() {
        matched = advance_prefix(&needle, &prefix, matched, line.trim_end());
        if matched == needle.len() {
            count += 1;
            if starts.len() < 10 {
                starts.push(i + 1 - matched);
            }
            matched = prefix[matched - 1]; // 重叠窗口也计入歧义诊断
        }
    }
    if count == 0 {
        return Ok(None);
    }
    if count > 1 {
        let lines: Vec<_> = starts.iter().map(|&n| (n + 1).to_string()).collect();
        return Err(ambiguity_error(count, &lines, display_path, true));
    }
    // 唯一匹配时再定位原始字节边界，保留未命中部分的混合换行。
    let mut lines = original.split_inclusive('\n');
    let start: usize = lines.by_ref().take(starts[0]).map(str::len).sum();
    let len: usize = lines.take(needle.len()).map(str::len).sum();
    let region = &original[start..start + len];
    let body = if old_text.ends_with('\n') {
        region
    } else {
        region
            .strip_suffix("\r\n")
            .or_else(|| region.strip_suffix('\n'))
            .unwrap_or(region)
    };
    let mut new = new_text.replace("\r\n", "\n");
    if region.contains("\r\n") || (!region.contains('\n') && orig_uses_crlf) {
        new = new.replace('\n', "\r\n");
    }
    updated.reserve(original.len() - body.len() + new.len());
    updated.push_str(&original[..start]);
    updated.push_str(&new);
    updated.push_str(&original[start + body.len()..]);
    finish_edit(
        original,
        updated,
        1,
        MatchTier::TrailingWhitespaceNormalized,
    )
    .map(Some)
}

fn ambiguity_error(
    count: usize,
    lines: &[String],
    display_path: &str,
    whitespace: bool,
) -> ToolError {
    let suffix = if count > 10 { ", ..." } else { "" };
    let mode = if whitespace {
        " (ignoring trailing whitespace)"
    } else {
        ""
    };
    let hint = if whitespace {
        ""
    } else {
        " or set replace_all=true"
    };
    ToolError::ExecutionFailed {
        message: format!(
            "old_text matched {count} times in '{display_path}'{mode} at lines {}{suffix}; provide more surrounding context{hint}",
            lines.join(", ")
        ),
    }
}

fn not_found_error(original: &str, old_text: &str, display_path: &str) -> ToolError {
    let anchor = old_text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_else(|| old_text.trim());

    let mut hint = String::new();
    if !anchor.is_empty() {
        let lower_anchor = anchor.to_ascii_lowercase();
        let mut best: Option<(usize, usize, &str)> = None;
        for (idx, line) in original.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let score = if trimmed == anchor {
                3
            } else if trimmed.contains(anchor) || anchor.contains(trimmed) {
                2
            } else {
                usize::from(trimmed.to_ascii_lowercase().contains(&lower_anchor))
            };
            if score > 0 && best.is_none_or(|(best_score, _, _)| score > best_score) {
                best = Some((score, idx + 1, trimmed));
                if score == 3 {
                    break;
                }
            }
        }
        if let Some((_, line_no, preview)) = best {
            let short = if preview.len() > 80 {
                let end = preview
                    .char_indices()
                    .take_while(|(i, _)| *i <= 80)
                    .last()
                    .map_or(0, |(i, _)| i);
                &preview[..end]
            } else {
                preview
            };
            let _ = write!(hint, " (closest match near L{line_no}: `{short}`)");
        }
    }

    ToolError::ExecutionFailed {
        message: format!("old_text was not found in '{display_path}'{hint}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier1_exact_match_preserves_crlf_line_endings() {
        let orig = "fn a() {}\r\nfn b() {}\r\n";
        let applied = apply_single_edit(
            orig,
            "fn a() {}",
            "fn a() {\n    println!(\"hi\");\n}",
            false,
            "win.rs",
        )
        .unwrap();
        assert_eq!(applied.tier, MatchTier::Exact);
        assert_eq!(
            applied.updated,
            "fn a() {\r\n    println!(\"hi\");\r\n}\r\nfn b() {}\r\n"
        );
    }

    #[test]
    fn tier1_exact_match_respects_mixed_eol_sections() {
        let orig = "unix_line\ncrlf_line\r\n";
        let lf_edit = apply_single_edit(orig, "unix_line", "lf_1\nlf_2", false, "mix.txt").unwrap();
        assert_eq!(lf_edit.updated, "lf_1\nlf_2\ncrlf_line\r\n");

        let crlf_edit =
            apply_single_edit(orig, "crlf_line", "cr_1\ncr_2", false, "mix.txt").unwrap();
        assert_eq!(crlf_edit.updated, "unix_line\ncr_1\r\ncr_2\r\n");
    }

    #[test]
    fn tier1_exact_match_allows_intentional_crlf_to_lf_and_explicit_mixed_eol_edits() {
        // 显式 CRLF -> LF 转换（old_text 已含显式换行）：必须原样保留 new_text
        let orig = "line1\r\nline2\r\n";
        let converted = apply_single_edit(
            orig,
            "line1\r\nline2\r\n",
            "line1\nline2\n",
            false,
            "eol.txt",
        )
        .unwrap();
        assert_eq!(converted.tier, MatchTier::Exact);
        assert_eq!(converted.updated, "line1\nline2\n");

        // old_text 含显式换行且 new_text 含混合行尾：原样保留 new_text
        let mixed_orig = "a\r\nb\r\nc\r\n";
        let mixed_edit = apply_single_edit(
            mixed_orig,
            "a\r\nb\r\n",
            "a\r\nunix_mid\nb\r\n",
            false,
            "mixed.txt",
        )
        .unwrap();
        assert_eq!(mixed_edit.tier, MatchTier::Exact);
        assert_eq!(mixed_edit.updated, "a\r\nunix_mid\nb\r\nc\r\n");

        // 单行 old_text 但 new_text 已显式包含 \r\n 与 \n 混合行尾：原样保留 new_text
        let explicit_mixed = apply_single_edit(
            "marker\r\nrest\r\n",
            "marker",
            "win_part\r\nunix_part\nend",
            false,
            "mixed2.txt",
        )
        .unwrap();
        assert_eq!(explicit_mixed.tier, MatchTier::Exact);
        assert_eq!(
            explicit_mixed.updated,
            "win_part\r\nunix_part\nend\r\nrest\r\n"
        );
    }
    #[test]
    fn normalized_offsets_track_adjacent_matches_and_unicode() {
        let result =
            apply_single_edit("前\r\n🦀\r\n🦀\r\n末\n", "🦀\n", "中\n", true, "mixed").unwrap();
        assert_eq!(result.tier, MatchTier::LineEndingNormalized);
        assert_eq!(result.replacements, 2);
        assert_eq!(result.updated, "前\r\n中\r\n中\r\n末\n");
        let result = apply_single_edit("a\nb\n", "a\r\nb", "c\r\nd", false, "unix").unwrap();
        assert_eq!(result.updated, "c\nd\n");
    }

    #[test]
    fn exact_replace_all_reuses_line_end_but_respects_mixed_endings() {
        let result = apply_single_edit("xx\nxx\r\nxx", "x", "a\nb", true, "mixed").unwrap();
        assert_eq!(result.updated, "a\nba\nb\na\r\nba\r\nb\r\na\r\nba\r\nb");
        assert_eq!(result.replacements, 6);
    }

    #[test]
    fn ambiguity_counts_overlaps_and_limits_diagnostics() {
        let error = apply_single_edit(&"x \n".repeat(14), "x\nx", "y", false, "f").unwrap_err();
        let ToolError::ExecutionFailed { message } = error else {
            unreachable!()
        };
        assert_eq!(
            message,
            "old_text matched 13 times in 'f' (ignoring trailing whitespace) at lines 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, ...; provide more surrounding context"
        );
        let error = apply_single_edit(&"xx\r\n".repeat(7), "x", "y", false, "f").unwrap_err();
        let ToolError::ExecutionFailed { message } = error else {
            unreachable!()
        };
        assert_eq!(
            message,
            "old_text matched 14 times in 'f' at lines 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, ...; provide more surrounding context or set replace_all=true"
        );
    }

    #[test]
    fn whitespace_match_falls_back_to_a_partial_prefix_and_reuses_output() {
        let result = edit_into(
            "a \na \na \nb \nend",
            "a\na\nb",
            "ok",
            false,
            "f",
            "stale".repeat(20),
        )
        .unwrap();
        assert_eq!(result.tier, MatchTier::TrailingWhitespaceNormalized);
        assert_eq!(result.updated, "a \nok\nend");
    }

    #[test]
    fn dense_replacements_and_repeated_prefixes() {
        let original = "x".repeat(64_000) + "\r\n";
        let edit = apply_single_edit(&original, "x", "y\nz", true, "dense").unwrap();
        assert_eq!(edit.replacements, 64_000);
        assert_eq!(edit.updated, "y\r\nz".repeat(64_000) + "\r\n");
        let needle = "x\n".repeat(4_000) + "y";
        let error = apply_single_edit(&"x \n".repeat(64_000), &needle, "new", false, "repeated")
            .unwrap_err();
        assert!(
            matches!(error, ToolError::ExecutionFailed{message} if message.contains("not found"))
        );
    }
}
