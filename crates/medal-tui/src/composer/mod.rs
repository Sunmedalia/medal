//! 多行交互式输入框编辑器与可复用单行编辑控件：
//! 扩展字素簇安全编辑（Emoji/ZWJ/组合字符）、词边界跳转、Bracketed Paste 原子胶囊、
//! 布局缓存与 IME 光标锚定。

mod editing;
mod render;
#[cfg(test)]
mod tests;
mod text_ops;

use std::cell::RefCell;

use medal_protocol::PolicyMode;

use render::CachedVisualLayout;

pub use text_ops::{SingleLineInput, next_grapheme_boundary, prev_grapheme_boundary};

/// 折叠大段粘贴文本的占位胶囊记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteSnippet {
    /// 胶囊序号。
    pub id: usize,
    /// 在编辑缓冲区展示的占位文本（如 `[Pasted #1 · 18 lines]`）。
    pub placeholder: String,
    /// 原始完整粘贴文本。
    pub content: String,
}

/// `Ctrl+R` 历史增量反向搜索状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseSearchState {
    /// 搜索关键字。
    pub query: String,
    /// 命中的历史记录索引列表（从新到旧）。
    pub matches: Vec<usize>,
    /// 当前选中偏移。
    pub selected: usize,
}

/// 渲染输入编辑器所需的外部上下文状态。
#[derive(Debug, Clone, Copy)]
pub struct ComposerRenderCtx<'a> {
    /// 当前是否处于 Turn / 压缩运行中（提示语转为 `↳ steer`）。
    pub busy: bool,
    /// 当前模型的 Provider 凭据是否已配置就绪。
    pub provider_ready: bool,
    /// 当前权限策略模式（驱动细线微妙着色与 Plan/YOLO 标签）。
    pub policy_mode: PolicyMode,
    /// 当前斜杠命令内联参数提示（灰字占位，如 `"[focus]"`）。
    pub inline_hint: Option<&'a str>,
    /// 临时复制反馈提示（显示在输入区顶部细线右侧）。
    pub copy_notice: Option<&'a str>,
    /// 全屏模式下未贴底时下方剩余行数（在顶细线右侧提示 `↓ N lines · End`）。
    pub scroll_below: Option<usize>,
}

/// 多行交互输入编辑器状态机。
#[derive(Debug, Clone)]
pub struct ComposerState {
    text: String,
    cursor: usize,
    text_revision: u64,
    layout_cache: RefCell<Option<CachedVisualLayout>>,
    sticky_col: Option<usize>,
    pastes: Vec<PasteSnippet>,
    next_paste_id: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    history_draft: String,
    history_draft_pastes: Vec<PasteSnippet>,
    reverse_search: Option<ReverseSearchState>,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ComposerState {
    /// 创建空输入编辑器。
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            text_revision: 0,
            layout_cache: RefCell::new(None),
            sticky_col: None,
            pastes: Vec::new(),
            next_paste_id: 1,
            history: Vec::new(),
            history_idx: None,
            history_draft: String::new(),
            history_draft_pastes: Vec::new(),
            reverse_search: None,
        }
    }

    /// 计算输入区域可用正文列宽（无左右竖框，仅预留左侧 2 列提示符，与 `desired_height`、`render` 及按键移动统一对齐）。
    pub const fn inner_width_for(total_width: u16) -> u16 {
        let w = total_width.saturating_sub(2);
        if w < 1 { 1 } else { w }
    }

    fn bump_revision(&mut self) {
        self.text_revision = self.text_revision.wrapping_add(1);
    }

    /// 返回当前缓冲原文（含粘贴占位标记）。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 返回当前光标字节偏移。
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// 缓冲区是否为空。
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// 当前输入是否以 `!` 开头（本地 Shell 逃逸模式）。
    pub fn is_shell_mode(&self) -> bool {
        self.text.trim_start().starts_with('!')
    }

    /// 是否正在进行 `Ctrl+R` 历史反向搜索。
    pub const fn is_reverse_searching(&self) -> bool {
        self.reverse_search.is_some()
    }
}
