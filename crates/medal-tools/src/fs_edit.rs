//! `edit_file` 工具：支持 3 级保守匹配（精确 -> 行尾归一化 -> 行尾空白容错）、陈旧检测与原子写盘的局部编辑工具。

use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;
use similar::TextDiff;

use crate::file_tracker::FileReadTracker;
use crate::util::{atomic_write_file, map_sandbox_err};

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
        let safe_path = ctx
            .sandbox
            .validate_path(std::path::Path::new(&args.path), PathAccess::Write)
            .map_err(|err| map_sandbox_err(&err))?;

        let meta =
            tokio::fs::metadata(&safe_path)
                .await
                .map_err(|err| ToolError::ExecutionFailed {
                    message: format!("failed to read '{}' for editing: {err}", args.path),
                })?;
        if let Some(tracker) = &self.tracker {
            tracker.check_editable(&safe_path, &args.path, &meta)?;
        }

        let original = tokio::fs::read_to_string(&safe_path).await.map_err(|err| {
            ToolError::ExecutionFailed {
                message: format!("failed to read '{}' for editing: {err}", args.path),
            }
        })?;

        let applied = apply_single_edit(
            &original,
            &args.old_text,
            &args.new_text,
            args.replace_all.unwrap_or(false),
            &args.path,
        )?;

        atomic_write_file(&safe_path, applied.updated.as_bytes(), &args.path).await?;
        if let Some(tracker) = &self.tracker
            && let Ok(new_meta) = tokio::fs::metadata(&safe_path).await
        {
            tracker.record(&safe_path, &new_meta);
        }

        let diff = TextDiff::from_lines(&original, &applied.updated)
            .unified_diff()
            .context_radius(3)
            .header(&args.path, &args.path)
            .to_string();

        Ok(ToolOutput::text(format!(
            "applied {} edit(s) to '{}'{}:\n{diff}",
            applied.replacements,
            args.path,
            applied.tier.note()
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

    // Tier 1：原样精确子串匹配
    let exact_offsets: Vec<usize> = original.match_indices(old_text).map(|(i, _)| i).collect();
    if !exact_offsets.is_empty() {
        if exact_offsets.len() > 1 && !replace_all {
            return Err(ambiguity_error(original, &exact_offsets, display_path));
        }
        let updated = if replace_all {
            original.replace(old_text, new_text)
        } else {
            original.replacen(old_text, new_text, 1)
        };
        return Ok(AppliedEdit {
            updated,
            replacements: if replace_all { exact_offsets.len() } else { 1 },
            tier: MatchTier::Exact,
        });
    }

    // Tier 2：CRLF/LF 行尾归一化匹配（仅按匹配区间保留原换行风格，不全局改写混合行尾文件的未改动部分）
    let orig_uses_crlf = original.contains("\r\n");
    if orig_uses_crlf || old_text.contains("\r\n") {
        let (norm_orig, byte_map) = normalize_crlf_with_map(original);
        let norm_old = old_text.replace("\r\n", "\n");
        let norm_new = new_text.replace("\r\n", "\n");
        let norm_offsets: Vec<usize> = norm_orig.match_indices(&norm_old).map(|(i, _)| i).collect();
        if !norm_offsets.is_empty() {
            if norm_old == norm_new {
                return Err(ToolError::InvalidInput {
                    message: "old_text and new_text only differ in line endings; no edit needed"
                        .to_owned(),
                });
            }
            if norm_offsets.len() > 1 && !replace_all {
                return Err(ambiguity_error(&norm_orig, &norm_offsets, display_path));
            }
            let targets = if replace_all {
                norm_offsets.as_slice()
            } else {
                &norm_offsets[..1]
            };
            let mut updated = String::with_capacity(original.len());
            let mut prev_orig_end = 0usize;
            for &norm_start in targets {
                let norm_end = norm_start + norm_old.len();
                let orig_start = byte_map[norm_start];
                let orig_end = byte_map[norm_end];
                updated.push_str(&original[prev_orig_end..orig_start]);
                let matched_slice = &original[orig_start..orig_end];
                if matched_slice.contains("\r\n") {
                    updated.push_str(&norm_new.replace('\n', "\r\n"));
                } else {
                    updated.push_str(&norm_new);
                }
                prev_orig_end = orig_end;
            }
            updated.push_str(&original[prev_orig_end..]);
            if updated == original {
                return Err(ToolError::InvalidInput {
                    message: "old_text and new_text produced no effective change".to_owned(),
                });
            }
            return Ok(AppliedEdit {
                updated,
                replacements: targets.len(),
                tier: MatchTier::LineEndingNormalized,
            });
        }
    }

    // Tier 3：仅在单点替换且唯一命中时，按行忽略行尾空白匹配
    if !replace_all
        && let Some(res) = try_trailing_whitespace_match(
            original,
            old_text,
            new_text,
            orig_uses_crlf,
            display_path,
        )?
    {
        return Ok(res);
    }

    Err(not_found_error(original, old_text, display_path))
}

/// 将 `\r\n` 归一化为 `\n`，同时构建从归一化字节偏移映射回原串字节偏移的索引表（含末尾哨兵）。
fn normalize_crlf_with_map(text: &str) -> (String, Vec<usize>) {
    let mut norm = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len() + 1);
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            map.push(i);
            norm.push('\n');
            i += 2;
        } else {
            let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
            norm.push_str(&text[i..i + ch_len]);
            for k in 0..ch_len {
                map.push(i + k);
            }
            i += ch_len;
        }
    }
    map.push(bytes.len());
    (norm, map)
}

struct LineSpan<'a> {
    start: usize,
    content_end: usize,
    full_end: usize,
    trimmed_end: &'a str,
}

fn split_line_spans(text: &str) -> Vec<LineSpan<'_>> {
    let mut spans = Vec::new();
    let mut pos = 0usize;
    let bytes = text.as_bytes();
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' {
            pos += 1;
        }
        let mut content_end = pos;
        if pos < bytes.len() && bytes[pos] == b'\n' {
            if content_end > start && bytes[content_end - 1] == b'\r' {
                content_end -= 1;
            }
            pos += 1;
        }
        spans.push(LineSpan {
            start,
            content_end,
            full_end: pos,
            trimmed_end: text[start..content_end].trim_end(),
        });
    }
    spans
}

fn try_trailing_whitespace_match(
    original: &str,
    old_text: &str,
    new_text: &str,
    orig_uses_crlf: bool,
    display_path: &str,
) -> Result<Option<AppliedEdit>, ToolError> {
    let has_trailing_nl = old_text.ends_with('\n');
    let needle_lines: Vec<&str> = old_text
        .strip_suffix("\r\n")
        .or_else(|| old_text.strip_suffix('\n'))
        .unwrap_or(old_text)
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).trim_end())
        .collect();
    if needle_lines.is_empty() {
        return Ok(None);
    }

    let spans = split_line_spans(original);
    if spans.len() < needle_lines.len() {
        return Ok(None);
    }

    let mut matched_windows = Vec::new();
    for win_start in 0..=(spans.len() - needle_lines.len()) {
        let matched = needle_lines
            .iter()
            .enumerate()
            .all(|(i, &needle)| spans[win_start + i].trimmed_end == needle);
        if matched {
            matched_windows.push(win_start);
        }
    }

    match matched_windows.as_slice() {
        [] => Ok(None),
        [win_start] => {
            let first = &spans[*win_start];
            let last = &spans[*win_start + needle_lines.len() - 1];
            let end_byte = if has_trailing_nl {
                last.full_end
            } else {
                last.content_end
            };
            let matched_region = &original[first.start..last.full_end];
            let region_uses_crlf = matched_region.contains("\r\n")
                || (!matched_region.contains('\n') && orig_uses_crlf);
            let normalized_new = if region_uses_crlf {
                new_text.replace("\r\n", "\n").replace('\n', "\r\n")
            } else {
                new_text.replace("\r\n", "\n")
            };
            let mut updated = String::with_capacity(
                original.len() - (end_byte - first.start) + normalized_new.len(),
            );
            updated.push_str(&original[..first.start]);
            updated.push_str(&normalized_new);
            updated.push_str(&original[end_byte..]);
            if updated == original {
                return Err(ToolError::InvalidInput {
                    message: "old_text and new_text produced no effective change".to_owned(),
                });
            }
            Ok(Some(AppliedEdit {
                updated,
                replacements: 1,
                tier: MatchTier::TrailingWhitespaceNormalized,
            }))
        }
        many => {
            let lines: Vec<String> = many
                .iter()
                .take(10)
                .map(|idx| (idx + 1).to_string())
                .collect();
            let suffix = if many.len() > 10 { ", ..." } else { "" };
            Err(ToolError::ExecutionFailed {
                message: format!(
                    "old_text matched {} times in '{display_path}' (ignoring trailing whitespace) at lines {}{suffix}; provide more surrounding context",
                    many.len(),
                    lines.join(", ")
                ),
            })
        }
    }
}

fn line_number_at(text: &str, byte_offset: usize) -> usize {
    text[..byte_offset].bytes().filter(|&b| b == b'\n').count() + 1
}

fn ambiguity_error(text: &str, offsets: &[usize], display_path: &str) -> ToolError {
    let lines: Vec<String> = offsets
        .iter()
        .take(10)
        .map(|&off| line_number_at(text, off).to_string())
        .collect();
    let suffix = if offsets.len() > 10 { ", ..." } else { "" };
    ToolError::ExecutionFailed {
        message: format!(
            "old_text matched {} times in '{display_path}' at lines {}{suffix}; provide more surrounding context or set replace_all=true",
            offsets.len(),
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
