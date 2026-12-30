//! 流式增量 Markdown 渲染缓存、安全块边界扫描器与续表分段提交逻辑。

use std::cell::RefCell;

use ratatui::text::Line;

use crate::theme::ThemePalette;
use crate::wrap::{VisualLineMeta, rewrap_visual_line_with_meta};

use super::code_block::{
    emit_open_fence_committed, emit_open_fence_committed_with_meta, ensure_fence_highlighter,
    render_code_fence_body_line, render_code_fence_footer, render_code_fence_header,
    render_open_fence_tail, render_open_fence_tail_with_meta,
};
use super::highlight::FenceHighlighter;
use super::{MarkdownRenderOptions, render_markdown_with_meta, render_markdown_with_options};

const STREAM_CODE_FENCE_CHUNK_LINES: usize = 12;
const STREAM_LONG_LIST_COMMIT_LINES: usize = 24;
const STREAM_LONG_TABLE_COMMIT_ROWS: usize = 24;
const STREAM_LONG_BLOCK_COMMIT_LINES: usize = 32;

#[derive(Debug, Clone)]
pub(super) struct StreamingFence {
    pub(super) fence_char: char,
    pub(super) fence_len: usize,
    pub(super) lang: String,
    pub(super) line_no: usize,
    pub(super) highlighter: Option<FenceHighlighter>,
}

#[derive(Debug, Clone)]
struct ActiveTailCache {
    buffer_len: usize,
    committed_bytes: usize,
    tail_fp: u64,
    width: u16,
    opts: MarkdownRenderOptions,
    theme_key: u64,
    lines: Vec<Line<'static>>,
}

fn fnv_mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn tail_fingerprint(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let head = if bytes.len() > 64 {
        &bytes[..64]
    } else {
        bytes
    };
    let tail = if bytes.len() > 64 {
        &bytes[bytes.len() - 64..]
    } else {
        bytes
    };
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ (bytes.len() as u64);
    hash = fnv_mix(hash, head);
    hash = fnv_mix(hash, &[0xff]);
    fnv_mix(hash, tail)
}

/// 采样前缀 `[..prefix_len]` 的 O(1) 指纹（头 64B + 尾 64B + 长度），防止跨 Turn/跨步骤复用过期前缀。
fn prefix_fingerprint(full_md: &str, prefix_len: usize) -> u64 {
    let slice = &full_md.as_bytes()[..prefix_len.min(full_md.len())];
    let head = if slice.len() > 64 {
        &slice[..64]
    } else {
        slice
    };
    let tail = if slice.len() > 64 {
        &slice[slice.len() - 64..]
    } else {
        slice
    };
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ (slice.len() as u64);
    hash = fnv_mix(hash, head);
    hash = fnv_mix(hash, &[0xfe]);
    fnv_mix(hash, tail)
}

/// 增量流式 Markdown 渲染缓存：仅在块边界提交稳定行，每次流式增量只重排当前未定型尾段，
/// 彻底消除 `/fullscreen` 实时视图中 O(N²) 全量重解析。
#[derive(Debug, Default, Clone)]
pub struct IncrementalMarkdownCache {
    width: u16,
    opts: MarkdownRenderOptions,
    theme_key: u64,
    source_committed_bytes: usize,
    source_total_bytes: usize,
    committed_prefix_fp: u64,
    tail_fp: u64,
    open_fence: Option<StreamingFence>,
    pending_table_header: Option<String>,
    has_emitted_block: bool,
    committed_lines: Vec<Line<'static>>,
    committed_meta: Vec<VisualLineMeta>,
    tail_lines: Vec<Line<'static>>,
    tail_meta: Vec<VisualLineMeta>,
}

impl IncrementalMarkdownCache {
    /// 清空全部缓存状态（例如新 Turn 启动或流式段落盘时调用）。
    pub fn clear(&mut self) {
        self.source_committed_bytes = 0;
        self.source_total_bytes = 0;
        self.committed_prefix_fp = 0;
        self.tail_fp = 0;
        self.open_fence = None;
        self.pending_table_header = None;
        self.has_emitted_block = false;
        self.committed_lines.clear();
        self.committed_meta.clear();
        self.tail_lines.clear();
        self.tail_meta.clear();
    }

    /// 同步最新流式 Markdown 原文并按需增量推进已提交行与尾部预览行。
    pub fn sync(
        &mut self,
        full_md: &str,
        width: u16,
        theme: &ThemePalette,
        opts: MarkdownRenderOptions,
    ) {
        if full_md.is_empty() {
            if self.source_total_bytes != 0 || !self.committed_lines.is_empty() {
                self.clear();
            }
            return;
        }
        let max_width = width.max(8);
        let theme_key = theme.cache_key();
        let prefix_matches = full_md.len() >= self.source_committed_bytes
            && full_md.is_char_boundary(self.source_committed_bytes)
            && prefix_fingerprint(full_md, self.source_committed_bytes) == self.committed_prefix_fp;
        let fp = tail_fingerprint(full_md);
        if prefix_matches
            && self.width == max_width
            && self.opts == opts
            && self.theme_key == theme_key
            && self.source_total_bytes == full_md.len()
            && self.tail_fp == fp
        {
            return;
        }

        let compatible = prefix_matches
            && self.width == max_width
            && self.opts == opts
            && self.theme_key == theme_key
            && full_md.len() >= self.source_total_bytes;
        if !compatible {
            self.clear();
            self.width = max_width;
            self.opts = opts;
            self.theme_key = theme_key;
        }

        self.advance_committed_blocks(full_md, max_width, theme, opts);
        self.rebuild_tail_lines(full_md, max_width, theme, opts);
        self.source_total_bytes = full_md.len();
        self.committed_prefix_fp = prefix_fingerprint(full_md, self.source_committed_bytes);
        self.tail_fp = fp;
    }

    #[allow(clippy::too_many_lines)]
    fn advance_committed_blocks(
        &mut self,
        full_md: &str,
        max_width: u16,
        theme: &ThemePalette,
        opts: MarkdownRenderOptions,
    ) {
        let mut newly_committed: Vec<(Line<'static>, VisualLineMeta)> = Vec::new();
        loop {
            let remaining = &full_md[self.source_committed_bytes..];
            if remaining.is_empty() {
                break;
            }
            if let Some(mut sf) = self.open_fence.take() {
                let consumed = emit_open_fence_committed_with_meta(
                    remaining,
                    &mut sf,
                    max_width,
                    theme,
                    opts,
                    &mut newly_committed,
                );
                if consumed == 0 {
                    self.open_fence = Some(sf);
                    break;
                }
                self.source_committed_bytes = self.source_committed_bytes.saturating_add(consumed);
                if sf.line_no != usize::MAX {
                    self.open_fence = Some(sf);
                    break;
                }
                continue;
            }

            let step = if self.pending_table_header.is_some() {
                match scan_continued_table_step(remaining) {
                    ContinuedTableStep::Step(s) => s,
                    ContinuedTableStep::NotTable => {
                        self.pending_table_header = None;
                        scan_commit_step(remaining)
                    }
                }
            } else {
                scan_commit_step(remaining)
            };

            match step {
                CommitStep::CompleteBlock(rel_end) => {
                    let chunk = &remaining[..rel_end];
                    let is_continued_rows =
                        self.pending_table_header.is_some() && chunk.trim_start().starts_with('|');
                    let rendered = if let Some(header) = self.pending_table_header.take() {
                        render_continued_table_chunk_with_meta(
                            &header, chunk, max_width, theme, opts,
                        )
                    } else {
                        render_markdown_with_meta(chunk, max_width, theme, opts)
                    };
                    if !rendered.is_empty() {
                        if self.has_emitted_block && !is_continued_rows {
                            newly_committed.push((Line::default(), VisualLineMeta::default()));
                        }
                        newly_committed.extend(rendered);
                        self.has_emitted_block = true;
                    }
                    self.source_committed_bytes =
                        self.source_committed_bytes.saturating_add(rel_end);
                }
                CommitStep::CompleteTableChunk {
                    rel_end,
                    header_and_sep,
                } => {
                    let chunk = &remaining[..rel_end];
                    let is_continued_rows =
                        self.pending_table_header.is_some() && chunk.trim_start().starts_with('|');
                    let rendered = if let Some(header) = self.pending_table_header.as_deref() {
                        render_continued_table_chunk_with_meta(
                            header, chunk, max_width, theme, opts,
                        )
                    } else {
                        render_markdown_with_meta(chunk, max_width, theme, opts)
                    };
                    if !rendered.is_empty() {
                        if self.has_emitted_block && !is_continued_rows {
                            newly_committed.push((Line::default(), VisualLineMeta::default()));
                        }
                        newly_committed.extend(rendered);
                        self.has_emitted_block = true;
                    }
                    if let Some(h) = header_and_sep {
                        self.pending_table_header = Some(h);
                    }
                    self.source_committed_bytes =
                        self.source_committed_bytes.saturating_add(rel_end);
                }
                CommitStep::StartFenceStream {
                    fence_open_end,
                    fence,
                } => {
                    self.pending_table_header = None;
                    if self.has_emitted_block {
                        newly_committed.push((Line::default(), VisualLineMeta::default()));
                    }
                    newly_committed.push((
                        render_code_fence_header(&fence.lang, None, 0, max_width, theme),
                        VisualLineMeta::default(),
                    ));
                    self.has_emitted_block = true;
                    self.source_committed_bytes =
                        self.source_committed_bytes.saturating_add(fence_open_end);
                    self.open_fence = Some(*fence);
                }
                CommitStep::None => break,
            }
        }

        for (raw, meta) in newly_committed {
            for (line, m) in rewrap_visual_line_with_meta(raw, meta, max_width) {
                self.committed_lines.push(line);
                self.committed_meta.push(m);
            }
        }
    }

    fn rebuild_tail_lines(
        &mut self,
        full_md: &str,
        max_width: u16,
        theme: &ThemePalette,
        opts: MarkdownRenderOptions,
    ) {
        self.tail_lines.clear();
        self.tail_meta.clear();
        let tail_src = &full_md[self.source_committed_bytes..];
        if tail_src.is_empty() {
            return;
        }
        let rendered_tail = if let Some(sf) = &self.open_fence {
            render_open_fence_tail_with_meta(tail_src, sf, max_width, theme, opts)
        } else if let Some(header) = self.pending_table_header.as_deref() {
            let is_continued_rows = tail_src.trim_start().starts_with('|');
            let mut rows =
                render_continued_table_chunk_with_meta(header, tail_src, max_width, theme, opts);
            if self.has_emitted_block && !is_continued_rows && !rows.is_empty() {
                rows.insert(0, (Line::default(), VisualLineMeta::default()));
            }
            rows
        } else {
            let mut rows = render_markdown_with_meta(tail_src, max_width, theme, opts);
            if self.has_emitted_block && !rows.is_empty() {
                rows.insert(0, (Line::default(), VisualLineMeta::default()));
            }
            rows
        };
        for (raw, meta) in rendered_tail {
            for (line, m) in rewrap_visual_line_with_meta(raw, meta, max_width) {
                self.tail_lines.push(line);
                self.tail_meta.push(m);
            }
        }
    }

    /// 返回已稳定定型的折行渲染结果切片。
    pub fn committed_lines(&self) -> &[Line<'static>] {
        &self.committed_lines
    }

    /// 返回已稳定定型行的软折与装饰槽元数据切片。
    pub(crate) fn committed_meta(&self) -> &[VisualLineMeta] {
        &self.committed_meta
    }

    /// 返回当前活跃未定型尾段的折行渲染结果切片。
    pub fn tail_lines(&self) -> &[Line<'static>] {
        &self.tail_lines
    }

    /// 返回当前活跃未定型尾段的软折与装饰槽元数据切片。
    pub(crate) fn tail_meta(&self) -> &[VisualLineMeta] {
        &self.tail_meta
    }

    /// 返回当前流式 Markdown 渲染后的总视觉行数。
    pub fn total_lines(&self) -> usize {
        self.committed_lines
            .len()
            .saturating_add(self.tail_lines.len())
    }
}

/// 流式 Markdown 增量收集器：在安全块边界将已完成行刷入原生 Scrollback，尾行保留在底部视口。
#[derive(Debug, Default)]
pub struct MarkdownStreamCollector {
    buffer: String,
    committed_bytes: usize,
    open_fence: Option<StreamingFence>,
    pending_table_header: Option<String>,
    has_emitted_block: bool,
    tail_cache: RefCell<Option<ActiveTailCache>>,
}

impl MarkdownStreamCollector {
    /// 创建空的流式 Markdown 收集器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 重置收集器状态。
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.committed_bytes = 0;
        self.open_fence = None;
        self.pending_table_header = None;
        self.has_emitted_block = false;
        self.tail_cache.borrow_mut().take();
    }

    /// 直接取出已累积的完整 Markdown 原文并清空缓冲（跳过渲染，供 Fullscreen 模式零开销落盘）。
    pub fn take_raw_and_clear(&mut self) -> String {
        self.committed_bytes = 0;
        self.open_fence = None;
        self.pending_table_header = None;
        self.has_emitted_block = false;
        self.tail_cache.borrow_mut().take();
        std::mem::take(&mut self.buffer)
    }

    /// 返回目前已收集的完整 Markdown 原文。
    pub fn full_markdown(&self) -> &str {
        &self.buffer
    }

    /// 追加新的流式文本增量。
    pub fn push_delta(&mut self, delta: &str) {
        self.buffer.push_str(delta);
    }

    /// 提取自上次提交以来已稳定定型的渲染行（默认启用行号）。
    pub fn take_committed_lines(&mut self, width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
        self.take_committed_lines_with_opts(width, theme, MarkdownRenderOptions::default())
    }

    /// 按指定渲染选项提取已定型行，准备刷入原生 Scrollback。
    pub fn take_committed_lines_with_opts(
        &mut self,
        width: u16,
        theme: &ThemePalette,
        opts: MarkdownRenderOptions,
    ) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let max_width = width.max(8);

        loop {
            let remaining = &self.buffer[self.committed_bytes..];
            if remaining.is_empty() {
                break;
            }

            if let Some(mut sf) = self.open_fence.take() {
                let consumed =
                    emit_open_fence_committed(remaining, &mut sf, max_width, theme, opts, &mut out);
                if consumed == 0 {
                    self.open_fence = Some(sf);
                    break;
                }
                self.committed_bytes = self.committed_bytes.saturating_add(consumed);
                if sf.line_no != usize::MAX {
                    self.open_fence = Some(sf);
                    break;
                }
                continue;
            }

            let step = if self.pending_table_header.is_some() {
                match scan_continued_table_step(remaining) {
                    ContinuedTableStep::Step(s) => s,
                    ContinuedTableStep::NotTable => {
                        self.pending_table_header = None;
                        scan_commit_step(remaining)
                    }
                }
            } else {
                scan_commit_step(remaining)
            };

            match step {
                CommitStep::CompleteBlock(rel_end) => {
                    let chunk = &remaining[..rel_end];
                    let is_continued_rows =
                        self.pending_table_header.is_some() && chunk.trim_start().starts_with('|');
                    let rendered = if let Some(header) = self.pending_table_header.take() {
                        render_continued_table_chunk(&header, chunk, max_width, theme, opts)
                    } else {
                        render_markdown_with_options(chunk, max_width, theme, opts)
                    };
                    if !rendered.is_empty() {
                        if self.has_emitted_block && !is_continued_rows {
                            out.push(Line::default());
                        }
                        out.extend(rendered);
                        self.has_emitted_block = true;
                    }
                    self.committed_bytes = self.committed_bytes.saturating_add(rel_end);
                }
                CommitStep::CompleteTableChunk {
                    rel_end,
                    header_and_sep,
                } => {
                    let chunk = &remaining[..rel_end];
                    let is_continued_rows =
                        self.pending_table_header.is_some() && chunk.trim_start().starts_with('|');
                    let rendered = if let Some(header) = self.pending_table_header.as_deref() {
                        render_continued_table_chunk(header, chunk, max_width, theme, opts)
                    } else {
                        render_markdown_with_options(chunk, max_width, theme, opts)
                    };
                    if !rendered.is_empty() {
                        if self.has_emitted_block && !is_continued_rows {
                            out.push(Line::default());
                        }
                        out.extend(rendered);
                        self.has_emitted_block = true;
                    }
                    if let Some(h) = header_and_sep {
                        self.pending_table_header = Some(h);
                    }
                    self.committed_bytes = self.committed_bytes.saturating_add(rel_end);
                }
                CommitStep::StartFenceStream {
                    fence_open_end,
                    fence,
                } => {
                    self.pending_table_header = None;
                    if self.has_emitted_block {
                        out.push(Line::default());
                    }
                    out.push(render_code_fence_header(
                        &fence.lang,
                        None,
                        0,
                        max_width,
                        theme,
                    ));
                    self.has_emitted_block = true;
                    self.committed_bytes = self.committed_bytes.saturating_add(fence_open_end);
                    self.open_fence = Some(*fence);
                }
                CommitStep::None => break,
            }
        }

        out
    }

    /// 渲染尚未提交到 Scrollback 的尾部预览行（默认启用行号）。
    pub fn active_tail_lines(&self, width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
        self.active_tail_lines_with_opts(width, theme, MarkdownRenderOptions::default())
    }

    /// 按指定渲染选项渲染尾部预览行（带内部缓存，供底部视口复用，避免单帧双倍解析）。
    pub fn active_tail_lines_with_opts(
        &self,
        width: u16,
        theme: &ThemePalette,
        opts: MarkdownRenderOptions,
    ) -> Vec<Line<'static>> {
        self.ensure_tail_cache(width, theme, opts);
        self.tail_cache
            .borrow()
            .as_ref()
            .map_or_else(Vec::new, |c| c.lines.clone())
    }

    /// 按指定渲染选项返回尾部预览行数（复用或预热缓存，不克隆行向量）。
    pub fn active_tail_line_count_with_opts(
        &self,
        width: u16,
        theme: &ThemePalette,
        opts: MarkdownRenderOptions,
    ) -> usize {
        self.ensure_tail_cache(width, theme, opts);
        self.tail_cache
            .borrow()
            .as_ref()
            .map_or(0, |c| c.lines.len())
    }

    fn ensure_tail_cache(&self, width: u16, theme: &ThemePalette, opts: MarkdownRenderOptions) {
        let remaining = &self.buffer[self.committed_bytes..];
        if remaining.is_empty() {
            self.tail_cache.borrow_mut().take();
            return;
        }
        let max_width = width.max(8);
        let theme_key = theme.cache_key();
        let fp = tail_fingerprint(remaining);
        {
            let borrowed = self.tail_cache.borrow();
            if borrowed.as_ref().is_some_and(|c| {
                c.buffer_len == self.buffer.len()
                    && c.committed_bytes == self.committed_bytes
                    && c.tail_fp == fp
                    && c.width == max_width
                    && c.opts == opts
                    && c.theme_key == theme_key
            }) {
                return;
            }
        }
        let lines = if let Some(sf) = &self.open_fence {
            render_open_fence_tail(remaining, sf, max_width, theme, opts)
        } else if let Some(header) = self.pending_table_header.as_deref() {
            render_continued_table_chunk(header, remaining, max_width, theme, opts)
        } else {
            render_markdown_with_options(remaining, max_width, theme, opts)
        };
        *self.tail_cache.borrow_mut() = Some(ActiveTailCache {
            buffer_len: self.buffer.len(),
            committed_bytes: self.committed_bytes,
            tail_fp: fp,
            width: max_width,
            opts,
            theme_key,
            lines,
        });
    }

    /// 刷新输出剩余所有未提交行并清空缓冲（默认启用行号）。
    pub fn finish(&mut self, width: u16, theme: &ThemePalette) -> (String, Vec<Line<'static>>) {
        self.finish_with_opts(width, theme, MarkdownRenderOptions::default())
    }

    /// 按指定渲染选项刷新输出全部未提交行并清空缓冲。
    pub fn finish_with_opts(
        &mut self,
        width: u16,
        theme: &ThemePalette,
        opts: MarkdownRenderOptions,
    ) -> (String, Vec<Line<'static>>) {
        let max_width = width.max(8);
        let mut tail = self.take_committed_lines_with_opts(max_width, theme, opts);

        let remaining = &self.buffer[self.committed_bytes..];
        if let Some(mut sf) = self.open_fence.take() {
            let line_text = remaining.trim_end_matches(['\r', '\n']);
            if !line_text.is_empty() && !is_fence_closer(remaining, sf.fence_char, sf.fence_len) {
                ensure_fence_highlighter(&mut sf, theme);
                let gutter_w = opts
                    .show_line_numbers
                    .then(|| sf.line_no.to_string().len().max(3));
                tail.extend(render_code_fence_body_line(
                    line_text,
                    sf.highlighter.as_mut(),
                    Some(sf.line_no),
                    gutter_w,
                    0,
                    max_width,
                    theme,
                ));
            }
            tail.push(render_code_fence_footer(0, max_width, theme));
        } else if !remaining.trim().is_empty() {
            let is_continued_rows =
                self.pending_table_header.is_some() && remaining.trim_start().starts_with('|');
            let rest = if let Some(header) = self.pending_table_header.take() {
                render_continued_table_chunk(&header, remaining, max_width, theme, opts)
            } else {
                render_markdown_with_options(remaining, max_width, theme, opts)
            };
            if !rest.is_empty() {
                if self.has_emitted_block && !is_continued_rows {
                    tail.push(Line::default());
                }
                tail.extend(rest);
            }
        }

        self.committed_bytes = 0;
        self.pending_table_header = None;
        self.has_emitted_block = false;
        self.tail_cache.borrow_mut().take();
        (std::mem::take(&mut self.buffer), tail)
    }
}

enum CommitStep {
    CompleteBlock(usize),
    CompleteTableChunk {
        rel_end: usize,
        header_and_sep: Option<String>,
    },
    StartFenceStream {
        fence_open_end: usize,
        fence: Box<StreamingFence>,
    },
    None,
}

fn is_top_level_list_marker(raw_line: &str) -> bool {
    if raw_line.starts_with([' ', '\t']) {
        return false;
    }
    if raw_line.starts_with("- ") || raw_line.starts_with("* ") || raw_line.starts_with("+ ") {
        return true;
    }
    let digits = raw_line.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && raw_line
            .get(digits..)
            .is_some_and(|rest| rest.starts_with(". ") || rest.starts_with(") "))
}

fn is_table_delimiter_row(trimmed: &str) -> bool {
    let inner = trimmed.trim_matches('|');
    !inner.is_empty()
        && inner.contains('-')
        && inner
            .chars()
            .all(|c| matches!(c, '-' | ':' | '|' | ' ' | '\t'))
}

fn render_continued_table_chunk(
    header_and_sep: &str,
    chunk: &str,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
) -> Vec<Line<'static>> {
    render_continued_table_chunk_with_meta(header_and_sep, chunk, max_width, theme, opts)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

fn render_continued_table_chunk_with_meta(
    header_and_sep: &str,
    chunk: &str,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let trimmed = chunk.trim_start();
    if trimmed.starts_with('|') {
        let mut combined = String::with_capacity(header_and_sep.len() + chunk.len());
        combined.push_str(header_and_sep);
        combined.push_str(chunk);
        let mut rendered = render_markdown_with_meta(&combined, max_width, theme, opts);
        // 剥离重复的表格顶框、表头行与表头分隔线，避免超过 24 行的续表重复渲染表头
        if let Some(sep_idx) = rendered.iter().position(|(line, _)| {
            line.spans
                .first()
                .is_some_and(|s| s.content.starts_with("├─"))
        }) {
            rendered.drain(..=sep_idx);
        }
        rendered
    } else {
        render_markdown_with_meta(chunk, max_width, theme, opts)
    }
}

enum ContinuedTableStep {
    Step(CommitStep),
    NotTable,
}

fn scan_continued_table_step(remaining: &str) -> ContinuedTableStep {
    let mut byte_pos = 0usize;
    let mut rows = 0usize;
    for raw_line in remaining.split_inclusive('\n') {
        if !raw_line.ends_with('\n') {
            break;
        }
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return ContinuedTableStep::Step(CommitStep::CompleteBlock(
                byte_pos.saturating_add(raw_line.len()),
            ));
        }
        if !trimmed.starts_with('|') {
            return if byte_pos > 0 {
                ContinuedTableStep::Step(CommitStep::CompleteBlock(byte_pos))
            } else {
                ContinuedTableStep::NotTable
            };
        }
        byte_pos = byte_pos.saturating_add(raw_line.len());
        rows = rows.saturating_add(1);
        if rows >= STREAM_LONG_TABLE_COMMIT_ROWS {
            return ContinuedTableStep::Step(CommitStep::CompleteTableChunk {
                rel_end: byte_pos,
                header_and_sep: None,
            });
        }
    }
    ContinuedTableStep::Step(CommitStep::None)
}

#[allow(clippy::too_many_lines)]
fn scan_commit_step(remaining: &str) -> CommitStep {
    let mut active_fence: Option<(usize, usize, StreamingFence, usize)> = None;
    let mut in_table = false;
    let mut table_header_line: Option<&str> = None;
    let mut table_sep_line: Option<&str> = None;
    let mut table_body_rows = 0usize;
    let mut in_quote = false;
    let mut byte_pos = 0usize;
    let mut best_block_end: Option<usize> = None;
    let mut non_fence_lines = 0usize;
    let mut list_commit_end: Option<usize> = None;
    let mut long_block_commit_end: Option<usize> = None;

    for raw_line in remaining.split_inclusive('\n') {
        let line_start = byte_pos;
        byte_pos = byte_pos.saturating_add(raw_line.len());
        if !raw_line.ends_with('\n') {
            break;
        }
        let trimmed = raw_line.trim();

        if let Some((_, _, ref sf, ref mut body_lines)) = active_fence {
            if is_fence_closer(raw_line, sf.fence_char, sf.fence_len) {
                active_fence = None;
                best_block_end = Some(byte_pos);
                non_fence_lines = 0;
            } else {
                *body_lines = body_lines.saturating_add(1);
            }
            continue;
        }

        if let Some((fence_char, fence_len, lang)) = parse_fence_opener(raw_line) {
            in_table = false;
            table_header_line = None;
            table_sep_line = None;
            table_body_rows = 0;
            in_quote = false;
            active_fence = Some((
                line_start,
                byte_pos,
                StreamingFence {
                    fence_char,
                    fence_len,
                    lang,
                    line_no: 1,
                    highlighter: None,
                },
                0,
            ));
            continue;
        }

        non_fence_lines = non_fence_lines.saturating_add(1);

        if trimmed.starts_with('>') {
            in_quote = true;
            in_table = false;
            table_header_line = None;
            table_sep_line = None;
            table_body_rows = 0;
            if non_fence_lines >= STREAM_LONG_BLOCK_COMMIT_LINES {
                long_block_commit_end = Some(byte_pos);
            }
            continue;
        }

        if trimmed.starts_with('|') {
            in_quote = false;
            if !in_table {
                in_table = true;
                table_header_line = Some(raw_line);
                table_sep_line = None;
                table_body_rows = 0;
            } else if table_sep_line.is_none() && is_table_delimiter_row(trimmed) {
                table_sep_line = Some(raw_line);
            } else if table_sep_line.is_some() {
                table_body_rows = table_body_rows.saturating_add(1);
                if table_body_rows >= STREAM_LONG_TABLE_COMMIT_ROWS && best_block_end.is_none() {
                    let header_and_sep = match (table_header_line, table_sep_line) {
                        (Some(h), Some(s)) => Some(format!("{h}{s}")),
                        _ => None,
                    };
                    return CommitStep::CompleteTableChunk {
                        rel_end: byte_pos,
                        header_and_sep,
                    };
                }
            }
            continue;
        }

        if in_table {
            if trimmed.is_empty() {
                in_table = false;
                table_header_line = None;
                table_sep_line = None;
                table_body_rows = 0;
                best_block_end = Some(byte_pos);
                non_fence_lines = 0;
            } else if !trimmed.contains('|') {
                in_table = false;
                table_header_line = None;
                table_sep_line = None;
                table_body_rows = 0;
            }
            continue;
        }

        if in_quote {
            if trimmed.is_empty() {
                in_quote = false;
                best_block_end = Some(byte_pos);
                non_fence_lines = 0;
            }
            continue;
        }

        if trimmed.is_empty() {
            best_block_end = Some(byte_pos);
            non_fence_lines = 0;
            list_commit_end = None;
            long_block_commit_end = None;
            continue;
        }

        if is_top_level_list_marker(raw_line)
            && non_fence_lines >= STREAM_LONG_LIST_COMMIT_LINES
            && line_start > 0
        {
            list_commit_end = Some(line_start);
        } else if non_fence_lines >= STREAM_LONG_BLOCK_COMMIT_LINES {
            long_block_commit_end = Some(byte_pos);
        }
    }

    if let Some(end) = best_block_end {
        return CommitStep::CompleteBlock(end);
    }

    if let Some((fence_start, fence_open_end, fence, body_lines)) = active_fence {
        if body_lines >= STREAM_CODE_FENCE_CHUNK_LINES {
            if fence_start > 0 && !remaining[..fence_start].trim().is_empty() {
                return CommitStep::CompleteBlock(fence_start);
            }
            return CommitStep::StartFenceStream {
                fence_open_end,
                fence: Box::new(fence),
            };
        }
        return CommitStep::None;
    }

    if let Some(end) = list_commit_end {
        return CommitStep::CompleteBlock(end);
    }

    if let Some(end) = long_block_commit_end {
        return CommitStep::CompleteBlock(end);
    }

    CommitStep::None
}

fn parse_fence_opener(raw_line: &str) -> Option<(char, usize, String)> {
    let no_nl = raw_line.trim_end_matches(['\r', '\n']);
    if no_nl.starts_with('\t') {
        return None;
    }
    let leading_spaces = no_nl.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let trimmed = no_nl[leading_spaces..].trim_end_matches([' ', '\t']);
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first as u8).count();
    if len < 3 {
        return None;
    }
    let info = trimmed[len..].trim();
    if first == '`' && info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("").to_owned();
    Some((first, len, lang))
}

pub(super) fn is_fence_closer(raw_line: &str, fence_char: char, fence_len: usize) -> bool {
    let no_nl = raw_line.trim_end_matches(['\r', '\n']);
    if no_nl.starts_with('\t') {
        return false;
    }
    let leading_spaces = no_nl.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let trimmed = no_nl[leading_spaces..].trim_end_matches([' ', '\t']);
    let count = trimmed
        .bytes()
        .take_while(|&b| b == fence_char as u8)
        .count();
    count >= fence_len && trimmed.len() == count
}
