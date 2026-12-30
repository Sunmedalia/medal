//! 流式块级 Markdown 渲染器（基于 `pulldown-cmark`）、对齐换行表格、行号代码块、Callout 与多语言高亮。

use std::cell::RefCell;

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::ThemePalette;
use crate::wrap::{
    VisualLineMeta, display_width, rewrap_visual_line_with_meta, truncate_str_to_width, wrap_line,
    wrap_line_with_meta,
};

const STREAM_CODE_FENCE_CHUNK_LINES: usize = 12;
const MAX_CODE_FRAME_WIDTH: u16 = 110;
const MIN_WIDTH_FOR_LINE_NUMBERS: u16 = 28;
const MAX_LINK_URL_DISPLAY: usize = 64;

/// Markdown 渲染可选项（例如是否显示代码块行号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkdownRenderOptions {
    /// 是否在代码块左侧渲染弱化行号槽。
    pub show_line_numbers: bool,
}

impl Default for MarkdownRenderOptions {
    fn default() -> Self {
        Self {
            show_line_numbers: true,
        }
    }
}

#[derive(Debug, Clone)]
struct StreamingFence {
    fence_char: char,
    fence_len: usize,
    lang: String,
    line_no: usize,
}

#[derive(Debug, Clone)]
struct ActiveTailCache {
    buffer_len: usize,
    committed_bytes: usize,
    tail_fp: u64,
    width: u16,
    opts: MarkdownRenderOptions,
    use_color: bool,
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
    use_color: bool,
    source_committed_bytes: usize,
    source_total_bytes: usize,
    committed_prefix_fp: u64,
    tail_fp: u64,
    open_fence: Option<StreamingFence>,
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
        let prefix_matches = full_md.len() >= self.source_committed_bytes
            && full_md.is_char_boundary(self.source_committed_bytes)
            && prefix_fingerprint(full_md, self.source_committed_bytes) == self.committed_prefix_fp;
        let fp = tail_fingerprint(full_md);
        if prefix_matches
            && self.width == max_width
            && self.opts == opts
            && self.use_color == theme.use_color
            && self.source_total_bytes == full_md.len()
            && self.tail_fp == fp
        {
            return;
        }

        let compatible = prefix_matches
            && self.width == max_width
            && self.opts == opts
            && self.use_color == theme.use_color
            && full_md.len() >= self.source_total_bytes;
        if !compatible {
            self.clear();
            self.width = max_width;
            self.opts = opts;
            self.use_color = theme.use_color;
        }

        self.advance_committed_blocks(full_md, max_width, theme, opts);
        self.rebuild_tail_lines(full_md, max_width, theme, opts);
        self.source_total_bytes = full_md.len();
        self.committed_prefix_fp = prefix_fingerprint(full_md, self.source_committed_bytes);
        self.tail_fp = fp;
    }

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

            match scan_commit_step(remaining) {
                CommitStep::CompleteBlock(rel_end) => {
                    let rendered =
                        render_markdown_with_meta(&remaining[..rel_end], max_width, theme, opts);
                    if !rendered.is_empty() {
                        if self.has_emitted_block {
                            newly_committed.push((Line::default(), VisualLineMeta::default()));
                        }
                        newly_committed.extend(rendered);
                        self.has_emitted_block = true;
                    }
                    self.source_committed_bytes =
                        self.source_committed_bytes.saturating_add(rel_end);
                }
                CommitStep::StartFenceStream {
                    fence_open_end,
                    fence,
                } => {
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
                    self.open_fence = Some(fence);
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
        self.has_emitted_block = false;
        self.tail_cache.borrow_mut().take();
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

            match scan_commit_step(remaining) {
                CommitStep::CompleteBlock(rel_end) => {
                    let rendered =
                        render_markdown_with_options(&remaining[..rel_end], max_width, theme, opts);
                    if !rendered.is_empty() {
                        if self.has_emitted_block {
                            out.push(Line::default());
                        }
                        out.extend(rendered);
                        self.has_emitted_block = true;
                    }
                    self.committed_bytes = self.committed_bytes.saturating_add(rel_end);
                }
                CommitStep::StartFenceStream {
                    fence_open_end,
                    fence,
                } => {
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
                    self.open_fence = Some(fence);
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
        let fp = tail_fingerprint(remaining);
        {
            let borrowed = self.tail_cache.borrow();
            if borrowed.as_ref().is_some_and(|c| {
                c.buffer_len == self.buffer.len()
                    && c.committed_bytes == self.committed_bytes
                    && c.tail_fp == fp
                    && c.width == max_width
                    && c.opts == opts
                    && c.use_color == theme.use_color
            }) {
                return;
            }
        }
        let lines = if let Some(sf) = &self.open_fence {
            render_open_fence_tail(remaining, sf, max_width, theme, opts)
        } else {
            render_markdown_with_options(remaining, max_width, theme, opts)
        };
        *self.tail_cache.borrow_mut() = Some(ActiveTailCache {
            buffer_len: self.buffer.len(),
            committed_bytes: self.committed_bytes,
            tail_fp: fp,
            width: max_width,
            opts,
            use_color: theme.use_color,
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
        if let Some(sf) = self.open_fence.take() {
            let line_text = remaining.trim_end_matches(['\r', '\n']);
            if !line_text.is_empty() && !is_fence_closer(remaining, sf.fence_char, sf.fence_len) {
                let lang_lower = sf.lang.to_ascii_lowercase();
                let gutter_w = opts
                    .show_line_numbers
                    .then(|| sf.line_no.to_string().len().max(3));
                tail.extend(render_code_fence_body_line(
                    line_text,
                    &lang_lower,
                    Some(sf.line_no),
                    gutter_w,
                    0,
                    max_width,
                    theme,
                ));
            }
            tail.push(render_code_fence_footer(0, max_width, theme));
        } else if !remaining.trim().is_empty() {
            let rest = render_markdown_with_options(remaining, max_width, theme, opts);
            if !rest.is_empty() {
                if self.has_emitted_block {
                    tail.push(Line::default());
                }
                tail.extend(rest);
            }
        }

        self.committed_bytes = 0;
        self.has_emitted_block = false;
        self.tail_cache.borrow_mut().take();
        (std::mem::take(&mut self.buffer), tail)
    }
}

fn emit_open_fence_committed(
    remaining: &str,
    sf: &mut StreamingFence,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
    out: &mut Vec<Line<'static>>,
) -> usize {
    let mut with_meta = Vec::new();
    let consumed =
        emit_open_fence_committed_with_meta(remaining, sf, max_width, theme, opts, &mut with_meta);
    out.extend(with_meta.into_iter().map(|(l, _)| l));
    consumed
}

fn emit_open_fence_committed_with_meta(
    remaining: &str,
    sf: &mut StreamingFence,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
    out: &mut Vec<(Line<'static>, VisualLineMeta)>,
) -> usize {
    let lang_lower = sf.lang.to_ascii_lowercase();
    let mut consumed = 0usize;
    let mut closed = false;

    for raw_line in remaining.split_inclusive('\n') {
        if !raw_line.ends_with('\n') {
            break;
        }
        consumed = consumed.saturating_add(raw_line.len());
        if is_fence_closer(raw_line, sf.fence_char, sf.fence_len) {
            out.push((
                render_code_fence_footer(0, max_width, theme),
                VisualLineMeta::default(),
            ));
            closed = true;
            break;
        }
        let line_text = raw_line.trim_end_matches(['\r', '\n']);
        let gutter_w = opts
            .show_line_numbers
            .then(|| sf.line_no.to_string().len().max(3));
        out.extend(render_code_fence_body_line_with_meta(
            line_text,
            &lang_lower,
            Some(sf.line_no),
            gutter_w,
            0,
            max_width,
            theme,
        ));
        sf.line_no = sf.line_no.saturating_add(1);
    }
    if closed {
        sf.line_no = usize::MAX;
    }
    consumed
}

fn render_open_fence_tail(
    remaining: &str,
    sf: &StreamingFence,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
) -> Vec<Line<'static>> {
    render_open_fence_tail_with_meta(remaining, sf, max_width, theme, opts)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

fn render_open_fence_tail_with_meta(
    remaining: &str,
    sf: &StreamingFence,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let lang_lower = sf.lang.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut consumed = 0usize;
    let mut closed = false;
    let mut next_no = sf.line_no;

    for raw_line in remaining.split_inclusive('\n') {
        consumed = consumed.saturating_add(raw_line.len());
        if raw_line.ends_with('\n') && is_fence_closer(raw_line, sf.fence_char, sf.fence_len) {
            out.push((
                render_code_fence_footer(0, max_width, theme),
                VisualLineMeta::default(),
            ));
            closed = true;
            break;
        }
        let line_text = raw_line.trim_end_matches(['\r', '\n']);
        let gutter_w = opts
            .show_line_numbers
            .then(|| next_no.to_string().len().max(3));
        out.extend(render_code_fence_body_line_with_meta(
            line_text,
            &lang_lower,
            Some(next_no),
            gutter_w,
            0,
            max_width,
            theme,
        ));
        next_no = next_no.saturating_add(1);
    }
    if closed && consumed < remaining.len() {
        let rest = render_markdown_with_meta(&remaining[consumed..], max_width, theme, opts);
        if !rest.is_empty() {
            out.push((Line::default(), VisualLineMeta::default()));
            out.extend(rest);
        }
    }
    out
}

enum CommitStep {
    CompleteBlock(usize),
    StartFenceStream {
        fence_open_end: usize,
        fence: StreamingFence,
    },
    None,
}

fn scan_commit_step(remaining: &str) -> CommitStep {
    let mut active_fence: Option<(usize, usize, StreamingFence, usize)> = None;
    let mut in_table = false;
    let mut in_quote = false;
    let mut byte_pos = 0usize;
    let mut best_block_end: Option<usize> = None;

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
            } else {
                *body_lines = body_lines.saturating_add(1);
            }
            continue;
        }

        if let Some((fence_char, fence_len, lang)) = parse_fence_opener(raw_line) {
            in_table = false;
            in_quote = false;
            active_fence = Some((
                line_start,
                byte_pos,
                StreamingFence {
                    fence_char,
                    fence_len,
                    lang,
                    line_no: 1,
                },
                0,
            ));
            continue;
        }

        if trimmed.starts_with('>') {
            in_quote = true;
            in_table = false;
            continue;
        }

        if trimmed.starts_with('|') {
            in_table = true;
            in_quote = false;
            continue;
        }

        if in_table {
            if trimmed.is_empty() {
                in_table = false;
                best_block_end = Some(byte_pos);
            } else if !trimmed.contains('|') {
                in_table = false;
            }
            continue;
        }

        if in_quote {
            if trimmed.is_empty() {
                in_quote = false;
                best_block_end = Some(byte_pos);
            }
            continue;
        }

        if trimmed.is_empty() {
            best_block_end = Some(byte_pos);
        }
    }

    if let Some(end) = best_block_end {
        return CommitStep::CompleteBlock(end);
    }

    if let Some((fence_start, fence_open_end, fence, body_lines)) = active_fence
        && body_lines >= STREAM_CODE_FENCE_CHUNK_LINES
    {
        if fence_start > 0 && !remaining[..fence_start].trim().is_empty() {
            return CommitStep::CompleteBlock(fence_start);
        }
        return CommitStep::StartFenceStream {
            fence_open_end,
            fence,
        };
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

fn is_fence_closer(raw_line: &str, fence_char: char, fence_len: usize) -> bool {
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

/// 将完整 Markdown 文本按指定列宽渲染为带样式的 [`Line`] 列表（默认显示代码块行号）。
pub fn render_markdown(input: &str, width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
    render_markdown_with_options(input, width, theme, MarkdownRenderOptions::default())
}

/// 按自定义 [`MarkdownRenderOptions`] 渲染完整 Markdown 文本。
pub fn render_markdown_with_options(
    input: &str,
    width: u16,
    theme: &ThemePalette,
    render_opts: MarkdownRenderOptions,
) -> Vec<Line<'static>> {
    render_markdown_with_meta(input, width, theme, render_opts)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

/// 按自定义 [`MarkdownRenderOptions`] 渲染 Markdown 并附带软折与装饰槽元数据。
pub(crate) fn render_markdown_with_meta(
    input: &str,
    width: u16,
    theme: &ThemePalette,
    render_opts: MarkdownRenderOptions,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let max_width = width.max(8);
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let parser = Parser::new_ext(input, opts);
    let mut renderer = MarkdownRenderer::new(max_width, theme, render_opts);
    for event in parser {
        renderer.handle_event(event);
    }
    renderer.finish_with_meta()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalloutKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl CalloutKind {
    fn from_gfm(kind: BlockQuoteKind) -> Self {
        match kind {
            BlockQuoteKind::Note => Self::Note,
            BlockQuoteKind::Tip => Self::Tip,
            BlockQuoteKind::Important => Self::Important,
            BlockQuoteKind::Warning => Self::Warning,
            BlockQuoteKind::Caution => Self::Caution,
        }
    }

    fn parse_prefix(raw: &str) -> Option<(Self, &str)> {
        let trimmed = raw.trim_start();
        let (kind, tag) = [
            (Self::Note, "[!NOTE]"),
            (Self::Tip, "[!TIP]"),
            (Self::Important, "[!IMPORTANT]"),
            (Self::Warning, "[!WARNING]"),
            (Self::Caution, "[!CAUTION]"),
        ]
        .into_iter()
        .find(|(_, marker)| {
            trimmed
                .get(..marker.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(marker))
        })?;
        let after = &trimmed[tag.len()..];
        let rest = after
            .strip_prefix('\n')
            .or_else(|| after.strip_prefix("\r\n"))
            .unwrap_or_else(|| after.trim_start_matches(' '));
        Some((kind, rest))
    }

    const fn header_badge(self) -> (&'static str, &'static str) {
        match self {
            Self::Note => ("ℹ", "NOTE"),
            Self::Tip => ("✦", "TIP"),
            Self::Important => ("⚑", "IMPORTANT"),
            Self::Warning => ("⚠", "WARNING"),
            Self::Caution => ("✖", "CAUTION"),
        }
    }

    const fn style(self, theme: &ThemePalette) -> Style {
        match self {
            Self::Note => theme.callout_note,
            Self::Tip => theme.callout_tip,
            Self::Important => theme.callout_important,
            Self::Warning => theme.callout_warn,
            Self::Caution => theme.callout_caution,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BlockquoteFrame {
    callout: Option<CalloutKind>,
    checked_marker: bool,
}

#[derive(Debug, Clone)]
struct LinkState {
    url: String,
    label: String,
}

struct MarkdownRenderer<'a> {
    max_width: u16,
    theme: &'a ThemePalette,
    render_opts: MarkdownRenderOptions,
    out: Vec<(Line<'static>, VisualLineMeta)>,
    cur_spans: Vec<Span<'static>>,
    style_stack: Vec<Style>,
    list_stack: Vec<Option<u64>>,
    quote_stack: Vec<BlockquoteFrame>,
    code_block: Option<(String, String)>,
    table_state: Option<TableBuilder>,
    pending_heading: Option<HeadingLevel>,
    active_heading: Option<HeadingLevel>,
    heading_chars: usize,
    need_list_prefix: bool,
    link_stack: Vec<LinkState>,
    image_stack: Vec<LinkState>,
}

impl<'a> MarkdownRenderer<'a> {
    fn new(max_width: u16, theme: &'a ThemePalette, render_opts: MarkdownRenderOptions) -> Self {
        Self {
            max_width,
            theme,
            render_opts,
            out: Vec::new(),
            cur_spans: Vec::new(),
            style_stack: vec![theme.normal],
            list_stack: Vec::new(),
            quote_stack: Vec::new(),
            code_block: None,
            table_state: None,
            pending_heading: None,
            active_heading: None,
            heading_chars: 0,
            need_list_prefix: false,
            link_stack: Vec::new(),
            image_stack: Vec::new(),
        }
    }

    fn current_style(&self) -> Style {
        self.style_stack
            .last()
            .copied()
            .unwrap_or(self.theme.normal)
    }

    fn quote_prefix(&self) -> Option<Span<'static>> {
        if self.quote_stack.is_empty() {
            return None;
        }
        let indent = "  ".repeat(self.list_stack.len().saturating_sub(1));
        if let Some(callout) = self.quote_stack.last().and_then(|q| q.callout) {
            let depth_bars = self.quote_stack.len().saturating_sub(1);
            let outer = "│ ".repeat(depth_bars);
            return Some(Span::styled(
                format!("{indent}{outer}┃ "),
                callout.style(self.theme),
            ));
        }
        let bars = "│ ".repeat(self.quote_stack.len());
        Some(Span::styled(format!("{indent}{bars}"), self.theme.quote))
    }

    fn push_hard_line(&mut self, line: Line<'static>) {
        self.out.push((line, VisualLineMeta::default()));
    }

    fn flush_paragraph(&mut self) {
        if self.cur_spans.is_empty() {
            return;
        }
        let line = Line::from(std::mem::take(&mut self.cur_spans));
        let list_depth = self.list_stack.len();
        if let Some(prefix) = self.quote_prefix() {
            self.out.extend(wrap_line_with_meta(
                &line,
                self.max_width,
                Some(prefix.clone()),
                Some(&prefix),
                false,
            ));
        } else if list_depth > 0 {
            let indent = "  ".repeat(list_depth.saturating_sub(1));
            let first = Span::styled(indent.clone(), self.theme.normal);
            let cont = Span::styled(format!("{indent}  "), self.theme.normal);
            self.out.extend(wrap_line_with_meta(
                &line,
                self.max_width,
                Some(first),
                Some(&cont),
                false,
            ));
        } else {
            self.out.extend(wrap_line_with_meta(
                &line,
                self.max_width,
                None,
                None,
                false,
            ));
        }
    }

    fn emit_callout_header(&mut self, kind: CalloutKind) {
        let (icon, label) = kind.header_badge();
        let style = kind.style(self.theme);
        let indent = "  ".repeat(self.list_stack.len().saturating_sub(1));
        let depth_bars = self.quote_stack.len().saturating_sub(1);
        let outer = "│ ".repeat(depth_bars);
        self.push_hard_line(Line::from(Span::styled(
            format!("{indent}{outer}┃ {icon} {label}"),
            style,
        )));
    }

    fn ensure_heading_prefix(&mut self) {
        if let Some(lvl) = self.pending_heading.take() {
            let glyph = match lvl {
                HeadingLevel::H1 => "▌ ",
                HeadingLevel::H2 => "◆ ",
                HeadingLevel::H3 => "▸ ",
                _ => "· ",
            };
            self.cur_spans
                .push(Span::styled(glyph, self.current_style()));
            self.heading_chars = self.heading_chars.saturating_add(display_width(glyph));
        }
    }

    fn handle_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.on_start(tag),
            Event::End(tag_end) => self.on_end(tag_end),
            Event::Text(txt) => self.on_text(&txt),
            Event::Code(code) => self.on_code(&code),
            Event::TaskListMarker(checked) => {
                self.need_list_prefix = false;
                let (marker, style) = if checked {
                    ("☑ ", self.theme.success)
                } else {
                    ("☐ ", self.theme.dim)
                };
                self.cur_spans.push(Span::styled(marker, style));
            }
            Event::SoftBreak => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push('\n');
                } else if let Some(tb) = &mut self.table_state {
                    tb.push_span(Span::raw(" "));
                } else {
                    self.cur_spans.push(Span::styled(" ", self.current_style()));
                }
            }
            Event::HardBreak => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push('\n');
                } else if let Some(tb) = &mut self.table_state {
                    tb.push_span(Span::raw("\n"));
                } else {
                    self.flush_paragraph();
                }
            }
            Event::Rule => {
                self.flush_paragraph();
                let rule_w = usize::from(self.max_width.min(60));
                self.push_hard_line(Line::from(Span::styled(
                    "─".repeat(rule_w),
                    self.theme.divider,
                )));
                self.push_hard_line(Line::default());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                if let Some((_, code)) = &mut self.code_block {
                    code.push_str(&html);
                } else if let Some(tb) = &mut self.table_state {
                    tb.push_span(Span::styled(html.into_string(), self.theme.dim));
                } else {
                    self.cur_spans
                        .push(Span::styled(html.into_string(), self.theme.dim));
                }
            }
            _ => {}
        }
    }

    fn on_start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush_paragraph();
                self.pending_heading = Some(level);
                self.active_heading = Some(level);
                self.heading_chars = 0;
                let h_style = match level {
                    HeadingLevel::H1 => self.theme.heading_1,
                    HeadingLevel::H2 => self.theme.heading_2,
                    _ => self.theme.heading_3,
                };
                self.style_stack.push(h_style);
            }
            Tag::BlockQuote(gfm_kind) => {
                self.flush_paragraph();
                let callout = gfm_kind.map(CalloutKind::from_gfm);
                self.quote_stack.push(BlockquoteFrame {
                    callout,
                    checked_marker: callout.is_some(),
                });
                let style = if callout.is_some() {
                    self.theme.normal
                } else {
                    self.theme.quote
                };
                self.style_stack.push(style);
                if let Some(c) = callout {
                    self.emit_callout_header(c);
                }
            }
            Tag::CodeBlock(kind) => {
                self.flush_paragraph();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code_block = Some((lang, String::new()));
            }
            Tag::List(start) => {
                self.flush_paragraph();
                self.list_stack.push(start);
            }
            Tag::Item => {
                self.flush_paragraph();
                self.need_list_prefix = true;
            }
            Tag::Emphasis => {
                let next = self.current_style().add_modifier(Modifier::ITALIC);
                self.style_stack.push(next);
            }
            Tag::Strong => {
                let next = self.current_style().add_modifier(Modifier::BOLD);
                self.style_stack.push(next);
            }
            Tag::Strikethrough => {
                let next = self.current_style().add_modifier(Modifier::CROSSED_OUT);
                self.style_stack.push(next);
            }
            Tag::Link { dest_url, .. } => {
                self.link_stack.push(LinkState {
                    url: dest_url.into_string(),
                    label: String::new(),
                });
                let next = self.theme.accent.add_modifier(Modifier::UNDERLINED);
                self.style_stack.push(next);
            }
            Tag::Image { dest_url, .. } => {
                self.image_stack.push(LinkState {
                    url: dest_url.into_string(),
                    label: String::new(),
                });
            }
            Tag::Table(alignments) => {
                self.flush_paragraph();
                self.table_state = Some(TableBuilder::new(alignments));
            }
            Tag::TableHead => {
                self.style_stack.push(self.theme.table_header);
                if let Some(tb) = &mut self.table_state {
                    tb.start_row();
                }
            }
            Tag::TableRow => {
                if let Some(tb) = &mut self.table_state {
                    tb.start_row();
                }
            }
            Tag::TableCell => {
                if let Some(tb) = &mut self.table_state {
                    tb.start_cell();
                }
            }
            _ => {}
        }
    }

    fn on_end(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::Heading(_) => {
                self.style_stack.pop();
                self.pending_heading = None;
                let lvl = self.active_heading.take();
                self.flush_paragraph();
                if lvl == Some(HeadingLevel::H1) && self.heading_chars > 0 {
                    let rule_w = self.heading_chars.min(usize::from(self.max_width));
                    self.push_hard_line(Line::from(Span::styled(
                        "─".repeat(rule_w),
                        self.theme.divider,
                    )));
                }
                self.heading_chars = 0;
                self.push_hard_line(Line::default());
            }
            TagEnd::Paragraph => {
                self.flush_paragraph();
                if self.list_stack.is_empty() && self.quote_stack.is_empty() {
                    self.push_hard_line(Line::default());
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_paragraph();
                self.style_stack.pop();
                self.quote_stack.pop();
                if self.quote_stack.is_empty() {
                    self.push_hard_line(Line::default());
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, code)) = self.code_block.take() {
                    let indent = self.list_stack.len().saturating_mul(2);
                    self.out.extend(render_fenced_code_block_with_meta(
                        &lang,
                        &code,
                        indent,
                        self.max_width,
                        self.theme,
                        self.render_opts,
                    ));
                    self.push_hard_line(Line::default());
                }
            }
            TagEnd::List(_) => {
                self.flush_paragraph();
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.push_hard_line(Line::default());
                }
            }
            TagEnd::Item => self.flush_paragraph(),
            TagEnd::Link => {
                if self.style_stack.len() > 1 {
                    self.style_stack.pop();
                }
                self.finish_link_tag();
            }
            TagEnd::Image => {
                self.finish_image_tag();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough
                if self.style_stack.len() > 1 =>
            {
                self.style_stack.pop();
            }
            TagEnd::TableHead => {
                if self.style_stack.len() > 1 {
                    self.style_stack.pop();
                }
                if let Some(tb) = &mut self.table_state {
                    tb.end_row();
                }
            }
            TagEnd::TableRow => {
                if let Some(tb) = &mut self.table_state {
                    tb.end_row();
                }
            }
            TagEnd::TableCell => {
                if let Some(tb) = &mut self.table_state {
                    tb.end_cell();
                }
            }
            TagEnd::Table => {
                if let Some(tb) = self.table_state.take() {
                    for line in tb.render(self.max_width, self.theme) {
                        self.push_hard_line(line);
                    }
                    self.push_hard_line(Line::default());
                }
            }
            _ => {}
        }
    }

    fn push_inline_token(&mut self, text: String, style: Style) {
        if let Some(tb) = &mut self.table_state {
            tb.push_span(Span::styled(text, style));
            return;
        }
        if self.need_list_prefix {
            self.need_list_prefix = false;
            push_list_bullet(&mut self.cur_spans, &mut self.list_stack, self.theme);
        }
        self.ensure_heading_prefix();
        if self.active_heading.is_some() {
            self.heading_chars = self.heading_chars.saturating_add(display_width(&text));
        }
        self.cur_spans.push(Span::styled(text, style));
    }

    fn finish_link_tag(&mut self) {
        let Some(link) = self.link_stack.pop() else {
            return;
        };
        let clean_url = link.url.trim();
        let clean_lbl = link.label.trim();
        if !clean_url.is_empty()
            && clean_lbl != clean_url
            && clean_url.strip_prefix("mailto:") != Some(clean_lbl)
        {
            let shown = truncate_str_to_width(clean_url, MAX_LINK_URL_DISPLAY);
            self.push_inline_token(format!(" ({shown})"), self.theme.link_url);
        }
    }

    fn finish_image_tag(&mut self) {
        let Some(img) = self.image_stack.pop() else {
            return;
        };
        let clean_url = img.url.trim();
        let clean_alt = img.label.trim();
        let label = if clean_alt.is_empty() {
            "[img]".to_owned()
        } else {
            format!("[img: {clean_alt}]")
        };
        self.push_inline_token(label, self.theme.dim);
        if !clean_url.is_empty() {
            let shown = truncate_str_to_width(clean_url, MAX_LINK_URL_DISPLAY);
            self.push_inline_token(format!(" ({shown})"), self.theme.link_url);
        }
    }

    fn on_text(&mut self, txt: &str) {
        if let Some((_, code)) = &mut self.code_block {
            code.push_str(txt);
            return;
        }
        if let Some(img) = self.image_stack.last_mut() {
            img.label.push_str(txt);
            return;
        }
        if let Some(top) = self.link_stack.last_mut() {
            top.label.push_str(txt);
        }
        let style = self.current_style();
        if let Some(tb) = &mut self.table_state {
            tb.push_span(Span::styled(txt.to_owned(), style));
            return;
        }

        let mut text_slice = txt;
        if let Some(frame) = self.quote_stack.last_mut()
            && !frame.checked_marker
        {
            frame.checked_marker = true;
            if let Some((kind, rest)) = CalloutKind::parse_prefix(txt) {
                frame.callout = Some(kind);
                if let Some(top) = self.style_stack.last_mut()
                    && *top == self.theme.quote
                {
                    *top = self.theme.normal;
                }
                self.emit_callout_header(kind);
                text_slice = rest;
                if text_slice.is_empty() {
                    return;
                }
            }
        }

        if self.need_list_prefix {
            self.need_list_prefix = false;
            push_list_bullet(&mut self.cur_spans, &mut self.list_stack, self.theme);
        }
        self.ensure_heading_prefix();
        if self.active_heading.is_some() {
            self.heading_chars = self.heading_chars.saturating_add(display_width(text_slice));
        }
        self.cur_spans
            .push(Span::styled(text_slice.to_owned(), self.current_style()));
    }

    fn on_code(&mut self, code: &str) {
        if let Some(img) = self.image_stack.last_mut() {
            img.label.push_str(code);
            return;
        }
        if let Some(top) = self.link_stack.last_mut() {
            top.label.push_str(code);
        }
        let rendered = if self.theme.use_color {
            code.to_owned()
        } else {
            format!("`{code}`")
        };
        if let Some(tb) = &mut self.table_state {
            tb.push_span(Span::styled(rendered, self.theme.code_inline));
            return;
        }
        if self.need_list_prefix {
            self.need_list_prefix = false;
            push_list_bullet(&mut self.cur_spans, &mut self.list_stack, self.theme);
        }
        self.ensure_heading_prefix();
        if self.active_heading.is_some() {
            self.heading_chars = self.heading_chars.saturating_add(display_width(&rendered));
        }
        self.cur_spans
            .push(Span::styled(rendered, self.theme.code_inline));
    }

    fn finish_with_meta(mut self) -> Vec<(Line<'static>, VisualLineMeta)> {
        self.flush_paragraph();
        while self.out.last().is_some_and(|(l, _)| l.spans.is_empty()) {
            self.out.pop();
        }
        self.out
    }
}

fn push_list_bullet(
    spans: &mut Vec<Span<'static>>,
    list_stack: &mut [Option<u64>],
    theme: &ThemePalette,
) {
    let depth = list_stack.len();
    let label = match list_stack.last_mut() {
        Some(Some(num)) => {
            let s = format!("{num}. ");
            *num = num.saturating_add(1);
            s
        }
        _ => match depth {
            1 => "• ".to_owned(),
            2 => "◦ ".to_owned(),
            _ => "▪ ".to_owned(),
        },
    };
    spans.push(Span::styled(label, theme.list_bullet));
}

fn render_code_fence_header(
    lang: &str,
    line_count: Option<usize>,
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
) -> Line<'static> {
    let frame_w = usize::from(max_width.clamp(8, MAX_CODE_FRAME_WIDTH)).saturating_sub(indent);
    let name = if lang.is_empty() { "code" } else { lang };
    let count_tag = line_count.map_or_else(String::new, |n| {
        if n == 1 {
            " · 1 line".to_owned()
        } else {
            format!(" · {n} lines")
        }
    });
    let header_label = truncate_str_to_width(&format!("╭─ {name}{count_tag} "), frame_w);
    let fill_len = frame_w.saturating_sub(display_width(&header_label));
    let pad = " ".repeat(indent);
    Line::from(vec![
        Span::raw(pad),
        Span::styled(header_label, theme.code_lang),
        Span::styled("─".repeat(fill_len), theme.code_fence),
    ])
}

fn render_code_fence_body_line(
    raw: &str,
    lang_lower: &str,
    line_no: Option<usize>,
    gutter_w: Option<usize>,
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    render_code_fence_body_line_with_meta(
        raw, lang_lower, line_no, gutter_w, indent, max_width, theme,
    )
    .into_iter()
    .map(|(l, _)| l)
    .collect()
}

fn render_code_fence_body_line_with_meta(
    raw: &str,
    lang_lower: &str,
    line_no: Option<usize>,
    gutter_w: Option<usize>,
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let highlighted = highlight_code_line(raw, lang_lower, theme);
    let pad = " ".repeat(indent);
    let avail_w = max_width.saturating_sub(u16::try_from(indent).unwrap_or(u16::MAX));
    let (first_pfx, cont_pfx) = if let (Some(num), Some(gw)) = (line_no, gutter_w)
        && avail_w >= MIN_WIDTH_FOR_LINE_NUMBERS
    {
        (
            Span::styled(format!("{pad}│ {num:>gw$} │ "), theme.code_gutter),
            Span::styled(format!("{pad}│ {} │ ", " ".repeat(gw)), theme.code_gutter),
        )
    } else {
        (
            Span::styled(format!("{pad}│ "), theme.code_fence),
            Span::styled(format!("{pad}│ "), theme.code_fence),
        )
    };
    wrap_line_with_meta(
        &highlighted,
        max_width.max(8),
        Some(first_pfx),
        Some(&cont_pfx),
        true,
    )
}

fn render_code_fence_footer(indent: usize, max_width: u16, theme: &ThemePalette) -> Line<'static> {
    let frame_w = usize::from(max_width.clamp(8, MAX_CODE_FRAME_WIDTH)).saturating_sub(indent);
    let bottom_w = frame_w.saturating_sub(1);
    Line::from(Span::styled(
        format!("{}╰{}", " ".repeat(indent), "─".repeat(bottom_w)),
        theme.code_fence,
    ))
}

fn render_fenced_code_block_with_meta(
    lang: &str,
    code: &str,
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let lang_lower = lang.to_ascii_lowercase();
    let raw_lines: Vec<&str> = code.trim_end_matches('\n').lines().collect();
    let body_lines = if raw_lines.is_empty() {
        vec![""]
    } else {
        raw_lines
    };
    let line_count = body_lines.len();
    let gutter_w = opts
        .show_line_numbers
        .then(|| line_count.to_string().len().max(2));

    let mut out = Vec::with_capacity(line_count + 2);
    out.push((
        render_code_fence_header(lang, Some(line_count), indent, max_width, theme),
        VisualLineMeta::default(),
    ));

    for (idx, raw) in body_lines.iter().enumerate() {
        out.extend(render_code_fence_body_line_with_meta(
            raw,
            &lang_lower,
            Some(idx + 1),
            gutter_w,
            indent,
            max_width,
            theme,
        ));
    }

    out.push((
        render_code_fence_footer(indent, max_width, theme),
        VisualLineMeta::default(),
    ));
    out
}

fn highlight_code_line(line: &str, lang: &str, theme: &ThemePalette) -> Line<'static> {
    if matches!(lang, "diff" | "patch") {
        let style = if line.starts_with('+') && !line.starts_with("+++") {
            theme.diff_add
        } else if line.starts_with('-') && !line.starts_with("---") {
            theme.diff_del
        } else if line.starts_with("@@") {
            theme.diff_hunk
        } else {
            theme.normal
        };
        return Line::from(Span::styled(line.to_owned(), style));
    }

    let comment_prefix = match lang {
        "python" | "py" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" | "ruby" | "rb" => {
            Some("#")
        }
        "sql" | "lua" | "hs" | "haskell" => Some("--"),
        "rust" | "rs" | "ts" | "tsx" | "js" | "jsx" | "go" | "c" | "cpp" | "cc" | "h" | "hpp"
        | "java" | "kt" | "kotlin" => Some("//"),
        _ => None,
    };

    let mut code_part = line;
    let mut comment_part: Option<&str> = None;

    if let Some(cp) = comment_prefix
        && let Some(idx) = find_unquoted_comment(line, cp, lang)
    {
        code_part = &line[..idx];
        comment_part = Some(&line[idx..]);
    }

    let mut spans = Vec::new();
    tokenize_code_segment(code_part, lang, theme, &mut spans);
    if let Some(comment) = comment_part {
        spans.push(Span::styled(comment.to_owned(), theme.code_comment));
    }
    Line::from(spans)
}

fn supports_backtick_quotes(lang: &str) -> bool {
    matches!(lang, "js" | "jsx" | "ts" | "tsx" | "go" | "sql")
}

fn supports_block_comments(lang: &str) -> bool {
    matches!(
        lang,
        "rust"
            | "rs"
            | "c"
            | "cpp"
            | "cc"
            | "h"
            | "hpp"
            | "java"
            | "kt"
            | "kotlin"
            | "css"
            | "sql"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
    )
}

fn rust_raw_string_len(text: &str, idx: usize) -> Option<usize> {
    if idx > 0
        && text[..idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let after_r = text[idx..].strip_prefix('r')?;
    let hashes = after_r.bytes().take_while(|&b| b == b'#').count();
    let body = after_r[hashes..].strip_prefix('"')?;
    let mut offset = 0usize;
    while let Some(pos) = body[offset..].find('"') {
        let q_idx = offset + pos;
        let after_q = &body[q_idx + 1..];
        if after_q.bytes().take(hashes).filter(|&b| b == b'#').count() == hashes {
            return Some(1 + hashes + 1 + q_idx + 1 + hashes);
        }
        offset = q_idx + 1;
    }
    Some(text.len() - idx)
}

fn is_rust_char_literal_end(after_quote: &str) -> Option<usize> {
    let mut chars = after_quote.chars();
    let first = chars.next()?;
    if first == '\'' {
        return None;
    }
    if first == '\\' {
        let esc = chars.next()?;
        let mut offset = 1 + esc.len_utf8();
        if esc == 'x' {
            for _ in 0..2 {
                offset += chars.next()?.len_utf8();
            }
        } else if esc == 'u' {
            if chars.next()? != '{' {
                return None;
            }
            offset += 1;
            loop {
                let c = chars.next()?;
                offset += c.len_utf8();
                if c == '}' {
                    break;
                }
            }
        }
        return (chars.next() == Some('\'')).then_some(offset + 1);
    }
    (chars.next() == Some('\'')).then_some(first.len_utf8() + 1)
}

fn find_unquoted_comment(line: &str, prefix: &str, lang: &str) -> Option<usize> {
    let is_rust = matches!(lang, "rust" | "rs");
    let backticks = supports_backtick_quotes(lang);
    let block_comments = supports_block_comments(lang);
    let mut in_quote: Option<char> = None;
    let mut in_block_comment = false;
    let mut escape = false;
    let mut idx = 0usize;

    while idx < line.len() {
        let rest = &line[idx..];
        let ch = rest.chars().next()?;
        if in_block_comment {
            if rest.starts_with("*/") {
                in_block_comment = false;
                idx += 2;
            } else {
                idx += ch.len_utf8();
            }
            continue;
        }
        if escape {
            escape = false;
            idx += ch.len_utf8();
            continue;
        }
        if ch == '\\' && in_quote.is_some() {
            escape = true;
            idx += 1;
            continue;
        }
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            idx += ch.len_utf8();
            continue;
        }
        if rest.starts_with(prefix) {
            return Some(idx);
        }
        if block_comments && rest.starts_with("/*") {
            in_block_comment = true;
            idx += 2;
            continue;
        }
        if is_rust
            && ch == 'r'
            && let Some(len) = rust_raw_string_len(line, idx)
        {
            idx += len;
            continue;
        }
        if ch == '"' || (backticks && ch == '`') {
            in_quote = Some(ch);
            idx += 1;
            continue;
        }
        if ch == '\'' {
            if is_rust {
                if let Some(len) = is_rust_char_literal_end(&line[idx + 1..]) {
                    idx += 1 + len;
                    continue;
                }
            } else {
                in_quote = Some('\'');
                idx += 1;
                continue;
            }
        }
        idx += ch.len_utf8();
    }
    None
}

fn tokenize_code_segment(
    segment: &str,
    lang: &str,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) {
    let is_rust = matches!(lang, "rust" | "rs");
    let block_comments = supports_block_comments(lang);
    let backticks = supports_backtick_quotes(lang);
    let mut idx = 0usize;
    let bytes = segment.as_bytes();
    while idx < bytes.len() {
        let ch = segment[idx..].chars().next().unwrap_or(' ');
        if block_comments && segment[idx..].starts_with("/*") {
            let end = segment[idx + 2..]
                .find("*/")
                .map_or(segment.len(), |rel| idx + 2 + rel + 2);
            spans.push(Span::styled(
                segment[idx..end].to_owned(),
                theme.code_comment,
            ));
            idx = end;
            continue;
        }
        if is_rust
            && ch == 'r'
            && let Some(len) = rust_raw_string_len(segment, idx)
        {
            spans.push(Span::styled(
                segment[idx..idx + len].to_owned(),
                theme.code_string,
            ));
            idx += len;
            continue;
        }
        if ch == '"' || (ch == '`' && backticks) {
            idx = consume_quoted_token(segment, idx, ch, theme, spans);
            continue;
        }
        if ch == '\'' {
            idx = consume_single_quote_token(segment, idx, lang, theme, spans);
            continue;
        }
        if ch == '#'
            && (segment[idx..].starts_with("#[") || segment[idx..].starts_with("#!["))
            && is_rust
        {
            idx = consume_attribute_bracket(segment, idx, theme, spans);
            continue;
        }
        if ch == '@'
            && segment[idx + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            let start = idx;
            idx += 1;
            while idx < bytes.len()
                && segment[idx..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
            {
                idx += 1;
            }
            spans.push(Span::styled(
                segment[start..idx].to_owned(),
                theme.code_attr,
            ));
            continue;
        }
        if ch.is_ascii_digit() {
            let start = idx;
            while idx < bytes.len()
                && segment[idx..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
            {
                idx += 1;
            }
            spans.push(Span::styled(
                segment[start..idx].to_owned(),
                theme.code_number,
            ));
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            idx = consume_identifier_token(segment, idx, lang, theme, spans);
            continue;
        }

        let start = idx;
        idx += ch.len_utf8();
        while idx < bytes.len() {
            let next = segment[idx..].chars().next().unwrap_or(' ');
            if matches!(next, '"' | '\'' | '`' | '#' | '@')
                || (block_comments && segment[idx..].starts_with("/*"))
                || next.is_ascii_digit()
                || next.is_ascii_alphabetic()
                || next == '_'
            {
                break;
            }
            idx += next.len_utf8();
        }
        spans.push(Span::styled(segment[start..idx].to_owned(), theme.normal));
    }
}

fn consume_quoted_token(
    segment: &str,
    mut idx: usize,
    quote: char,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    let start = idx;
    idx += quote.len_utf8();
    let mut esc = false;
    while idx < segment.len() {
        let c = segment[idx..].chars().next().unwrap_or(' ');
        idx += c.len_utf8();
        if esc {
            esc = false;
            continue;
        }
        if c == '\\' {
            esc = true;
        } else if c == quote {
            break;
        }
    }
    spans.push(Span::styled(
        segment[start..idx].to_owned(),
        theme.code_string,
    ));
    idx
}

fn consume_single_quote_token(
    segment: &str,
    idx: usize,
    lang: &str,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    if matches!(lang, "rust" | "rs") {
        let after = &segment[idx + 1..];
        let mut chars = after.chars();
        if let Some(c1) = chars.next()
            && (c1.is_ascii_alphabetic() || c1 == '_')
            && chars.next() != Some('\'')
        {
            let mut end = idx + 1 + c1.len_utf8();
            while end < segment.len()
                && segment[end..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                end += 1;
            }
            spans.push(Span::styled(segment[idx..end].to_owned(), theme.code_type));
            return end;
        }
    }
    consume_quoted_token(segment, idx, '\'', theme, spans)
}

fn consume_attribute_bracket(
    segment: &str,
    mut idx: usize,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    let start = idx;
    let mut depth = 0usize;
    while idx < segment.len() {
        let c = segment[idx..].chars().next().unwrap_or(' ');
        idx += c.len_utf8();
        if c == '[' {
            depth += 1;
        } else if c == ']' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                break;
            }
        }
    }
    spans.push(Span::styled(
        segment[start..idx].to_owned(),
        theme.code_attr,
    ));
    idx
}

fn consume_identifier_token(
    segment: &str,
    mut idx: usize,
    lang: &str,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    let start = idx;
    while idx < segment.len()
        && segment[idx..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        idx += 1;
    }
    let word = &segment[start..idx];
    let rest_trimmed = segment[idx..].trim_start();
    let next_ch = rest_trimmed.chars().next();
    let style = if is_keyword(word, lang) {
        theme.code_keyword
    } else if matches!(lang, "toml" | "yaml" | "yml" | "json") && matches!(next_ch, Some(':' | '='))
    {
        theme.code_type
    } else if next_ch == Some('(') {
        theme.code_fn
    } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        theme.code_type
    } else {
        theme.normal
    };
    spans.push(Span::styled(word.to_owned(), style));
    idx
}

const RUST_KW: &[&str] = &[
    "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "for", "in", "while", "loop",
    "if", "else", "match", "return", "async", "await", "use", "mod", "crate", "self", "Self",
    "const", "static", "type", "where", "true", "false",
];
const PY_KW: &[&str] = &[
    "def", "class", "import", "from", "as", "if", "elif", "else", "for", "while", "return",
    "yield", "async", "await", "with", "try", "except", "lambda", "True", "False", "None",
];
const JS_KW: &[&str] = &[
    "function",
    "const",
    "let",
    "var",
    "type",
    "interface",
    "export",
    "import",
    "from",
    "if",
    "else",
    "for",
    "while",
    "return",
    "async",
    "await",
    "class",
    "extends",
    "true",
    "false",
    "null",
    "undefined",
];
const GO_KW: &[&str] = &[
    "func",
    "package",
    "import",
    "type",
    "struct",
    "interface",
    "var",
    "const",
    "if",
    "else",
    "for",
    "range",
    "switch",
    "case",
    "return",
    "defer",
    "go",
    "select",
    "chan",
    "true",
    "false",
    "nil",
];
const C_JAVA_KW: &[&str] = &[
    "class",
    "struct",
    "enum",
    "public",
    "private",
    "protected",
    "static",
    "final",
    "const",
    "void",
    "return",
    "if",
    "else",
    "for",
    "while",
    "switch",
    "case",
    "import",
    "include",
    "namespace",
    "using",
    "new",
    "true",
    "false",
    "null",
    "nullptr",
];
const SQL_KW: &[&str] = &[
    "SELECT", "FROM", "WHERE", "JOIN", "LEFT", "RIGHT", "INNER", "ON", "GROUP", "BY", "ORDER",
    "LIMIT", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "CREATE", "TABLE", "AS", "AND",
    "OR", "NOT", "NULL",
];
const CONFIG_KW: &[&str] = &["true", "false", "null"];
const SHELL_KW: &[&str] = &[
    "if", "then", "else", "fi", "for", "do", "done", "case", "esac", "export",
];

fn is_keyword(word: &str, lang: &str) -> bool {
    match lang {
        "rust" | "rs" => RUST_KW.contains(&word),
        "python" | "py" => PY_KW.contains(&word),
        "ts" | "tsx" | "js" | "jsx" => JS_KW.contains(&word),
        "go" => GO_KW.contains(&word),
        "c" | "cpp" | "cc" | "h" | "hpp" | "java" | "kt" | "kotlin" => C_JAVA_KW.contains(&word),
        "sql" => SQL_KW.iter().any(|k| k.eq_ignore_ascii_case(word)),
        "json" | "toml" | "yaml" | "yml" => CONFIG_KW.contains(&word),
        "sh" | "bash" | "zsh" => SHELL_KW.contains(&word),
        _ => false,
    }
}

struct TableBuilder {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    current_row: Vec<Vec<Span<'static>>>,
    current_cell: Vec<Span<'static>>,
}

impl TableBuilder {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            rows: Vec::new(),
            current_row: Vec::new(),
            current_cell: Vec::new(),
        }
    }

    fn start_row(&mut self) {
        self.current_row.clear();
    }

    fn end_row(&mut self) {
        if !self.current_row.is_empty() {
            self.rows.push(std::mem::take(&mut self.current_row));
        }
    }

    fn start_cell(&mut self) {
        self.current_cell.clear();
    }

    fn end_cell(&mut self) {
        let mut cell = std::mem::take(&mut self.current_cell);
        if let Some(first) = cell.first_mut() {
            let trimmed = first.content.trim_start().to_owned();
            first.content = trimmed.into();
        }
        if let Some(last) = cell.last_mut() {
            let trimmed = last.content.trim_end().to_owned();
            last.content = trimmed.into();
        }
        cell.retain(|s| !s.content.is_empty());
        self.current_row.push(cell);
    }

    fn push_span(&mut self, span: Span<'static>) {
        self.current_cell.push(span);
    }

    fn render(self, max_width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
        if self.rows.is_empty() {
            return Vec::new();
        }
        let col_count = self.rows.iter().map(Vec::len).max().unwrap_or(0);
        if col_count == 0 {
            return Vec::new();
        }
        let widths = allocate_table_widths(&self.rows, col_count, max_width);
        let top_seg: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();

        let mut out = Vec::with_capacity(self.rows.len() * 2 + 2);
        out.push(Line::from(Span::styled(
            format!("╭─{}─╮", top_seg.join("─┬─")),
            theme.table_border,
        )));

        for (row_idx, row) in self.rows.iter().enumerate() {
            let wrapped_cols: Vec<Vec<Line<'static>>> = widths
                .iter()
                .enumerate()
                .map(|(col_idx, col_w)| {
                    let cell_spans = row.get(col_idx).cloned().unwrap_or_default();
                    let col_u16 = u16::try_from(*col_w).unwrap_or(u16::MAX).max(1);
                    wrap_line(&Line::from(cell_spans), col_u16, None, None)
                })
                .collect();
            let row_h = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1).max(1);
            for sub in 0..row_h {
                out.push(render_table_visual_row(
                    row_idx == 0,
                    sub,
                    &wrapped_cols,
                    &widths,
                    &self.alignments,
                    theme,
                ));
            }
            if row_idx == 0 && self.rows.len() > 1 {
                out.push(Line::from(Span::styled(
                    format!("├─{}─┤", top_seg.join("─┼─")),
                    theme.table_border,
                )));
            }
        }

        out.push(Line::from(Span::styled(
            format!("╰─{}─╯", top_seg.join("─┴─")),
            theme.table_border,
        )));
        out
    }
}

fn allocate_table_widths(
    rows: &[Vec<Vec<Span<'static>>>],
    col_count: usize,
    max_width: u16,
) -> Vec<usize> {
    let overhead = col_count.saturating_mul(3).saturating_add(1);
    let min_col = if overhead.saturating_add(col_count.saturating_mul(3)) <= usize::from(max_width)
    {
        3
    } else {
        1
    };
    let mut widths = vec![min_col; col_count];
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            let w: usize = cell.iter().map(|s| display_width(s.content.as_ref())).sum();
            widths[idx] = widths[idx].max(w);
        }
    }
    let budget = usize::from(max_width)
        .saturating_sub(overhead)
        .max(col_count.saturating_mul(min_col));
    let mut total: usize = widths.iter().sum();
    while total > budget {
        let Some((widest_idx, _)) = widths
            .iter()
            .enumerate()
            .filter(|(_, w)| **w > min_col)
            .max_by_key(|(_, w)| **w)
        else {
            break;
        };
        widths[widest_idx] = widths[widest_idx].saturating_sub(1);
        total = total.saturating_sub(1);
    }
    widths
}

fn line_display_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum()
}

fn render_table_visual_row(
    is_header: bool,
    sub_row: usize,
    wrapped_cols: &[Vec<Line<'static>>],
    widths: &[usize],
    alignments: &[Alignment],
    theme: &ThemePalette,
) -> Line<'static> {
    let mut spans = vec![Span::styled("│ ", theme.table_border)];
    for (col_idx, col_w) in widths.iter().enumerate() {
        let line_opt = wrapped_cols
            .get(col_idx)
            .and_then(|lines| lines.get(sub_row));
        let line_w = line_opt.map_or(0, line_display_width);
        let pad_total = col_w.saturating_sub(line_w);
        let align = alignments.get(col_idx).copied().unwrap_or(Alignment::None);
        let (left_pad, right_pad) = match align {
            Alignment::Right => (pad_total, 0),
            Alignment::Center => (pad_total / 2, pad_total - (pad_total / 2)),
            Alignment::Left | Alignment::None => (0, pad_total),
        };
        if left_pad > 0 {
            spans.push(Span::raw(" ".repeat(left_pad)));
        }
        if let Some(cell_line) = line_opt {
            for s in &cell_line.spans {
                let st = if is_header && s.style == theme.normal {
                    theme.table_header
                } else {
                    s.style
                };
                spans.push(Span::styled(s.content.clone(), st));
            }
        }
        if right_pad > 0 {
            spans.push(Span::raw(" ".repeat(right_pad)));
        }
        let border = if col_idx + 1 == widths.len() {
            " │"
        } else {
            " │ "
        };
        spans.push(Span::styled(border, theme.table_border));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines_to_text(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn incremental_markdown_commits_completed_blocks_and_fences() {
        let theme = ThemePalette::adaptive(true);
        let mut stream = MarkdownStreamCollector::new();

        stream.push_delta("# Title\n\nFirst paragraph");
        let lines1 = stream.take_committed_lines(60, &theme);
        assert_ne!(lines1, Vec::new());
        assert_ne!(stream.active_tail_lines(60, &theme), Vec::new());

        stream.push_delta(" continued.\n\n```rust\nlet x = 42;\n```\n\n");
        let lines2 = stream.take_committed_lines(60, &theme);
        assert!(lines2.len() >= 4);

        let (full, rest) = stream.finish(60, &theme);
        assert!(full.contains("let x = 42;"));
        assert_eq!(rest, Vec::new());
    }

    #[test]
    fn renders_tables_lists_and_blockquotes_within_width() {
        let theme = ThemePalette::adaptive(false);
        let md =
            "- item one\n- [x] done\n\n| ColA | ColB |\n|---|---|\n| foo | bar |\n\n> quoted line";
        let lines = render_markdown(md, 40, &theme);
        let joined = lines_to_text(&lines).join("\n");
        assert!(joined.contains("• item one"));
        assert!(joined.contains("☑ done"));
        assert!(joined.contains("╭─"));
        assert!(joined.contains("╰─"));
        assert!(joined.contains("ColA"));
        assert!(joined.contains("│ quoted line"));
    }

    #[test]
    fn incremental_long_code_fence_preserves_every_line_and_single_frame() {
        let theme = ThemePalette::adaptive(true);
        let mut stream = MarkdownStreamCollector::new();
        let mut emitted = Vec::new();

        stream.push_delta("Intro line\n```rust\n");
        emitted.extend(stream.take_committed_lines(60, &theme));

        for chunk_start in (1..=30).step_by(3) {
            for i in chunk_start..(chunk_start + 3).min(31) {
                stream.push_delta(&format!("let v_{i} = {i}; // line {i}\n"));
            }
            emitted.extend(stream.take_committed_lines(60, &theme));
        }

        let tail_during = lines_to_text(&stream.active_tail_lines(60, &theme));
        assert!(tail_during.iter().all(|l| !l.contains("╭─ rust")));

        stream.push_delta("```\n\nDone.\n");
        emitted.extend(stream.take_committed_lines(60, &theme));
        let (_, final_rest) = stream.finish(60, &theme);
        emitted.extend(final_rest);

        let all = lines_to_text(&emitted);
        let headers = all.iter().filter(|l| l.contains("╭─ rust")).count();
        let footers = all.iter().filter(|l| l.starts_with('╰')).count();
        assert_eq!(headers, 1, "expected exactly 1 header in {all:#?}");
        assert_eq!(footers, 1, "expected exactly 1 footer in {all:#?}");
        for i in 1..=30 {
            let needle = format!("let v_{i} = {i};");
            assert!(all.iter().any(|l| l.contains(&needle)));
        }
        assert!(all.iter().any(|l| l.contains("Intro line")));
        assert!(all.iter().any(|l| l.contains("Done.")));
    }

    #[test]
    fn incremental_markdown_handles_resize_tilde_and_nested_fences() {
        let theme = ThemePalette::adaptive(false);
        let mut stream = MarkdownStreamCollector::new();
        let mut emitted = Vec::new();

        stream.push_delta("# Alpha\n\nFirst block wraps cleanly across narrow widths.\n\n");
        emitted.extend(stream.take_committed_lines(80, &theme));

        stream.push_delta("Second block wraps differently after resize.\n\n");
        emitted.extend(stream.take_committed_lines(30, &theme));

        stream.push_delta("````markdown\n");
        for i in 1..=14 {
            if i == 5 {
                stream.push_delta("```rust\n");
            } else if i == 7 {
                stream.push_delta("```\n");
            } else {
                stream.push_delta(&format!("outer line {i}\n"));
            }
            emitted.extend(stream.take_committed_lines(60, &theme));
        }
        stream.push_delta("````\n\n~~~sh\necho hi\n~~~\n");
        let (_, tail) = stream.finish(60, &theme);
        emitted.extend(tail);

        let all = lines_to_text(&emitted).join("\n");
        assert_eq!(all.matches("First block").count(), 1);
        assert_eq!(all.matches("Second block").count(), 1);
        assert!(all.contains("outer line 1"));
        assert!(all.contains("outer line 14"));
        assert!(all.contains("echo hi"));
    }

    #[test]
    fn rich_markdown_renders_wrapped_aligned_tables_callouts_links_and_line_numbers() {
        let theme = ThemePalette::adaptive(true);
        let md = "\
# `Core` Heading\n\n\
## Sub Section\n\n\
| Name | Description with long words | Count |\n\
|:-----|:---------------------------:|------:|\n\
| `fn` | Wraps cleanly across multiple lines without cutting data | 42 |\n\n\
> [!WARNING]\n\
> Keep sandbox enabled.\n\n\
See [medal docs](https://example.com/docs) and:\n\
- level one\n  - level two\n    - level three\n\n\
```sql\nSELECT id, count(*) FROM users WHERE active = TRUE; -- fetch\n```";

        let lines = render_markdown(md, 54, &theme);
        let joined = lines_to_text(&lines).join("\n");
        assert!(joined.contains("▌ Core Heading"), "{joined}");
        assert!(!joined.contains("`Core`"), "{joined}");
        assert!(joined.contains("fn"), "{joined}");
        assert!(!joined.contains("`fn`"), "{joined}");
        assert!(joined.contains("───"), "{joined}");
        assert!(joined.contains("◆ Sub Section"), "{joined}");
        assert!(joined.contains("╭─"), "{joined}");
        assert!(joined.contains("╰─"), "{joined}");
        assert!(joined.contains("multiple"), "{joined}");
        assert!(joined.contains("data"), "{joined}");
        assert!(joined.contains("┃ ⚠ WARNING"), "{joined}");
        assert!(joined.contains("┃ Keep sandbox enabled."), "{joined}");
        assert!(
            joined.contains("medal docs (https://example.com/docs)"),
            "{joined}"
        );
        assert!(joined.contains("• level one"), "{joined}");
        assert!(joined.contains("◦ level two"), "{joined}");
        assert!(joined.contains("▪ level three"), "{joined}");
        assert!(joined.contains("╭─ sql · 1 line"), "{joined}");
        assert!(joined.contains(" 1 │ SELECT"), "{joined}");

        let no_nums = render_markdown_with_options(
            "```rust\nlet x: &'a str = \"hi\";\n```",
            60,
            &theme,
            MarkdownRenderOptions {
                show_line_numbers: false,
            },
        );
        let no_num_txt = lines_to_text(&no_nums).join("\n");
        assert!(no_num_txt.contains("│ let x:"));
        assert!(!no_num_txt.contains(" 1 │"));
    }

    #[test]
    fn wide_tables_syntax_comments_fences_and_images_handle_edge_cases() {
        let theme = ThemePalette::adaptive(true);

        // 1. Wide table with 200-char cell stays <= 60 cols with no trailing space after last border
        let long_cell = "word ".repeat(40);
        let tbl = format!("| Key | Description |\n|---|---|\n| k1 | {long_cell} |\n");
        let tbl_lines = render_markdown(&tbl, 60, &theme);
        for line in &tbl_lines {
            let txt: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                display_width(&txt) <= 60,
                "table row exceeded width 60: {txt:?}"
            );
            assert!(
                !txt.ends_with(' '),
                "table row has trailing space after border: {txt:?}"
            );
        }

        // 2. Single-quoted strings in JS/Py/SQL, inline block comments, /*/, Rust EOL lifetime & #![allow]
        let js = highlight_code_line("const url = 'https://example.com'; // real", "js", &theme);
        assert!(
            js.spans
                .iter()
                .any(|s| s.style == theme.code_string && s.content.contains("https://example.com"))
        );
        assert!(
            js.spans
                .iter()
                .any(|s| s.style == theme.code_comment && s.content == "// real")
        );

        let py = highlight_code_line("s = 'color #fff' # note", "py", &theme);
        assert!(
            py.spans
                .iter()
                .any(|s| s.style == theme.code_string && s.content.contains("#fff"))
        );
        assert!(
            py.spans
                .iter()
                .any(|s| s.style == theme.code_comment && s.content == "# note")
        );

        let sql = highlight_code_line("SELECT 'a--b' -- c", "sql", &theme);
        assert!(
            sql.spans
                .iter()
                .any(|s| s.style == theme.code_string && s.content.contains("a--b"))
        );

        let inline_c = highlight_code_line("let x = /* note */ 42; /*/", "rust", &theme);
        assert!(
            inline_c
                .spans
                .iter()
                .any(|s| s.style == theme.code_comment && s.content == "/* note */")
        );
        assert!(
            inline_c
                .spans
                .iter()
                .any(|s| s.style == theme.code_number && s.content == "42")
        );
        assert!(
            inline_c
                .spans
                .iter()
                .any(|s| s.style == theme.code_comment && s.content == "/*/")
        );

        let rust_eol = highlight_code_line("#![allow(dead_code)] where T: 'a", "rust", &theme);
        assert!(
            rust_eol
                .spans
                .iter()
                .any(|s| s.style == theme.code_attr && s.content == "#![allow(dead_code)]")
        );
        assert!(
            rust_eol
                .spans
                .iter()
                .any(|s| s.style == theme.code_type && s.content == "'a")
        );

        let raw_rust = highlight_code_line("let s = r#\"a // b\\\"#; // real", "rust", &theme);
        assert!(
            raw_rust
                .spans
                .iter()
                .any(|s| s.style == theme.code_comment && s.content == "// real")
        );

        // 3. Indented 4-space ``` inside a fenced code block does not prematurely close stream
        let mut stream = MarkdownStreamCollector::new();
        stream.push_delta("```markdown\n");
        for i in 1..=13 {
            if i == 5 {
                stream.push_delta("    ```\n");
            } else {
                stream.push_delta(&format!("line {i}\n"));
            }
        }
        let mut emitted = lines_to_text(&stream.take_committed_lines(60, &theme));
        stream.push_delta("```\n");
        let (_, tail) = stream.finish(60, &theme);
        emitted.extend(lines_to_text(&tail));
        assert_eq!(emitted.iter().filter(|l| l.starts_with('╰')).count(), 1);
        assert!(emitted.iter().any(|l| l.contains("    ```")));

        // 4. Image links render alt text and URL
        let img = render_markdown("![arch diagram](https://example.com/a.png)", 60, &theme);
        let img_txt = lines_to_text(&img).join("\n");
        assert!(img_txt.contains("[img: arch diagram] (https://example.com/a.png)"));
    }

    #[test]
    fn inline_code_strips_backticks_in_color_and_handles_cjk_separators() {
        let md = "运行 `cargo check`、`cargo test` 或 `cargo clippy`";
        let colored = ThemePalette::adaptive(true);
        let c_lines = render_markdown(md, 80, &colored);
        let c_text = lines_to_text(&c_lines).join("\n");
        assert_eq!(c_text, "运行 cargo check、cargo test 或 cargo clippy");
        assert!(!c_text.contains('`'));

        let spans: Vec<_> = c_lines.iter().flat_map(|l| l.spans.iter()).collect();
        for cmd in ["cargo check", "cargo test", "cargo clippy"] {
            assert!(
                spans
                    .iter()
                    .any(|s| s.content == cmd && s.style == colored.code_inline),
                "expected styled inline code span for {cmd}: {spans:?}"
            );
        }
        for sep in ["、", " 或 "] {
            assert!(
                spans
                    .iter()
                    .any(|s| s.content == sep && s.style == colored.normal),
                "expected plain separator span for {sep:?}: {spans:?}"
            );
        }

        let mono = ThemePalette::adaptive(false);
        let m_lines = render_markdown(md, 80, &mono);
        assert!(
            m_lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .any(|s| s.content == "`cargo check`" && s.style == mono.code_inline)
        );
    }

    #[test]
    fn incremental_markdown_cache_streams_blocks_fences_and_reuses_tail_cache() {
        let theme = ThemePalette::adaptive(true);
        let opts = MarkdownRenderOptions {
            show_line_numbers: true,
        };
        let mut cache = IncrementalMarkdownCache::default();
        let full = "First paragraph.\n\n```rust\nlet x = 1;\nlet y = 2;\n```\n\nStreaming tail...";
        let mut cur = String::new();
        for ch in full.chars() {
            cur.push(ch);
            cache.sync(&cur, 60, &theme, opts);
        }
        assert_ne!(cache.committed_lines(), []);
        assert_ne!(cache.tail_lines(), []);
        let joined: String = cache
            .committed_lines()
            .iter()
            .chain(cache.tail_lines())
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("First paragraph."), "{joined}");
        assert!(joined.contains("let x = 1;"), "{joined}");
        assert!(joined.contains("Streaming tail..."), "{joined}");

        // 相同长度重复同步走 O(1) 缓存命中，结果稳定
        let before_total = cache.total_lines();
        cache.sync(&cur, 60, &theme, opts);
        assert_eq!(cache.total_lines(), before_total);

        // 跨轮替换为更长但前缀完全不同的新内容时，必须整块重建而非拼入旧轮前缀
        let next_turn = "Completely different second turn answer with more content than the first paragraph and code block combined.";
        cache.sync(next_turn, 60, &theme, opts);
        let next_joined: String = cache
            .committed_lines()
            .iter()
            .chain(cache.tail_lines())
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            next_joined.contains("Completely different second turn"),
            "{next_joined}"
        );
        assert!(!next_joined.contains("First paragraph."), "{next_joined}");

        // Collector 内部尾行缓存与行数统计保持一致
        let mut col = MarkdownStreamCollector::new();
        col.push_delta("Live **bold** tail");
        let cnt = col.active_tail_line_count_with_opts(60, &theme, opts);
        let lines = col.active_tail_lines_with_opts(60, &theme, opts);
        assert_eq!(cnt, lines.len());
        assert!(cnt >= 1);
    }
}
