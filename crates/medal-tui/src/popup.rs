//! 自动补全浮窗（`/` 命令、参数与异步 `@file` 模糊索引）、交互选择器与审批面板。

use std::collections::VecDeque;
use std::path::PathBuf;

use ignore::WalkBuilder;
use medal_core::RewindPoint;
use medal_protocol::{CapabilityKind, SessionId, ToolCallId, TurnId};
use medal_provider::WireProtocol;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::chrome::{render_box_bottom_hints, render_box_top, render_key_hint_spans};
use crate::composer::SingleLineInput;
use crate::diff::build_edit_preview_diff;
use crate::overlay_auth::AuthOverlayState;
use crate::overlay_doctor::DoctorOverlayState;
use crate::overlay_question::UserQuestionOverlayState;
use crate::overlay_settings::SettingsOverlayState;
use crate::overlay_statusbar::StatusBarOverlayState;
use crate::theme::ThemePalette;
use crate::transcript::format_tool_header;
use crate::wrap::{
    display_width, strip_model_vendor, truncate_line_to_width, truncate_str_to_width, wrap_line,
};

const MAX_INDEXED_FILES: usize = 4_000;
pub(crate) const MAX_POPUP_ROWS: usize = 8;

/// 斜杠命令参数补全种类（与 `medal-cli` 注册表一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCompleterKind {
    /// 无补全候选。
    None,
    /// 补全斜杠命令名（用于 `/help <cmd>`）。
    CommandName,
    /// 补全策略模式。
    PolicyMode,
    /// 补全推理思考深度。
    Effort,
    /// 补全模型 ID。
    ModelId,
    /// 补全会话 ID。
    SessionId,
    /// 补全 `/plan` 参数。
    PlanArg,
    /// 补全 `/permissions` 子动作。
    PermissionsAction,
    /// 补全 `/memory` 子动作。
    MemoryAction,
    /// 补全 `/review` 选项。
    ReviewFlag,
    /// 补全工作区相对路径。
    FilePath,
    /// 补全提供商 ID（用于 `/login` 与 `/logout`）。
    ProviderId,
    /// 补全 `/models` 子动作。
    ModelsAction,
    /// 补全 `/config` 子动作。
    ConfigAction,
    /// 补全 `/doctor` 子动作。
    DoctorAction,
    /// 补全 `/sessions` 子动作。
    SessionsAction,
    /// 补全 `/fullscreen` 子动作。
    FullscreenArg,
    /// 补全 `/statusbar` 预设与动作。
    StatusBarArg,
}

/// 斜杠命令元信息快照（供实时补全与 `/help` 展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandItem {
    /// 主命令名（不含 `/`）。
    pub name: String,
    /// 别名列表。
    pub aliases: Vec<String>,
    /// 所属分类标题。
    pub category: String,
    /// 参数签名提示。
    pub arg_hint: Option<String>,
    /// 单行描述。
    pub summary: String,
    /// 参数补全类型。
    pub completer: SlashCompleterKind,
}

/// 模型目录候选项（供 `Ctrl+P` / `/model` 选择器使用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelOption {
    /// 提供商标识。
    pub provider_id: String,
    /// 模型 ID。
    pub model_id: String,
    /// 展示名。
    pub display_name: String,
    /// 线协议。
    pub protocol: WireProtocol,
    /// 上下文窗口长度。
    pub context_window: u64,
    /// 最大输出长度。
    pub max_output_tokens: u64,
    /// 是否支持思考。
    pub supports_thinking: bool,
    /// 输入单价（$/1M tokens）。
    pub input_per_mtok: Option<f64>,
    /// 输出单价（$/1M tokens）。
    pub output_per_mtok: Option<f64>,
    /// 当前是否已有可用凭据（或免密本地网关）。
    pub auth_ready: bool,
    /// 凭据来源标签（如 `"auth.json"` / `"env"` / `"no key"`）。
    pub auth_tag: Option<String>,
}

/// 会话候选项（供 `/resume` 交互选择器使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOption {
    /// 会话 ID。
    pub id: SessionId,
    /// 最近使用的模型名。
    pub model: String,
    /// 人类可读标题。
    pub title: Option<String>,
    /// 绑定的工作区根目录。
    pub workspace_root: Option<String>,
    /// 事件条目数。
    pub entry_count: usize,
    /// 最近活跃时间戳（毫秒）。
    pub updated_at_ms: i64,
    /// 是否为当前正在运行的会话。
    pub is_current: bool,
}

/// 工作区相对路径模糊搜索索引（由后台线程异步构建，永不阻塞渲染）。
#[derive(Debug, Clone, Default)]
pub struct FileIndex {
    /// 相对工作区的有序路径清单（目录后缀 `/`）。
    pub files: Vec<String>,
    /// 后台初次扫描是否已完成。
    pub ready: bool,
}

/// 在独立后台线程扫描工作区路径并发送给主 TUI 循环。
pub fn spawn_workspace_indexer(workspace_root: PathBuf, tx: mpsc::Sender<Vec<String>>) {
    std::thread::spawn(move || {
        let walker = WalkBuilder::new(&workspace_root)
            .max_depth(Some(6))
            .hidden(false)
            .filter_entry(|e| e.file_name() != ".git" && e.file_name() != "target")
            .build();

        let mut files = Vec::new();
        for entry in walker.flatten() {
            let path = entry.path();
            if path == workspace_root {
                continue;
            }
            let Ok(rel) = path.strip_prefix(&workspace_root) else {
                continue;
            };
            let mut label = rel.display().to_string();
            if path.is_dir() {
                label.push('/');
            }
            files.push(label);
            if files.len() >= MAX_INDEXED_FILES {
                break;
            }
        }
        files.sort();
        let _ = tx.blocking_send(files);
    });
}

/// 模糊子序列打分器：优先前缀匹配、路径边界与文件名匹配，并返回命中字符下标。
pub fn fuzzy_score(haystack: &str, needle: &str) -> Option<(i32, Vec<usize>)> {
    if needle.is_empty() {
        return Some((0, Vec::new()));
    }
    let hay_chars: Vec<char> = haystack.chars().collect();
    let needle_chars: Vec<char> = needle.to_ascii_lowercase().chars().collect();
    let mut positions = Vec::with_capacity(needle_chars.len());
    let mut score = 0i32;
    let mut h_idx = 0usize;
    let mut prev_match: Option<usize> = None;

    for &nc in &needle_chars {
        let mut found = None;
        while h_idx < hay_chars.len() {
            let hc = hay_chars[h_idx].to_ascii_lowercase();
            if hc == nc {
                found = Some(h_idx);
                h_idx += 1;
                break;
            }
            h_idx += 1;
        }
        let pos = found?;
        positions.push(pos);
        score += 10;
        if pos == 0 {
            score += 20;
        }
        if prev_match.is_some_and(|p| p + 1 == pos) {
            score += 15;
        }
        if pos > 0 && matches!(hay_chars[pos - 1], '/' | '_' | '-' | ':' | '.') {
            score += 12;
        }
        prev_match = Some(pos);
    }

    // 较短候选在相同命中分下排名更靠前
    score -= i32::try_from(hay_chars.len().min(200)).unwrap_or(200);
    Some((score, positions))
}

/// 单条自动补全候选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    /// 主展示字符串。
    pub display: String,
    /// 选中后替换进编辑器的文本。
    pub replacement: String,
    /// 右侧说明文本。
    pub description: String,
    /// `display` 中的模糊命中字符下标（用于高亮）。
    pub match_indices: Vec<usize>,
    /// 接受命令后是否自动补尾随空格。
    pub append_space: bool,
    /// 若为 `true`，说明选中后仍需继续输入或补全后续片段（如目录或前置 Flag），按 `Enter` 不直接提交。
    pub continues_input: bool,
}

/// 当前自动补全弹窗触发的上下文类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutocompleteKind {
    /// 无补全。
    #[default]
    None,
    /// 正在补全 `/<command>` 主命令。
    SlashCommand,
    /// 正在补全 `/<command> <arg>` 参数。
    SlashArg,
    /// 正在补全 `@<path>` 工作区文件。
    AtFile,
}

/// 编辑区上方的自动补全浮动面板状态。
#[derive(Debug, Clone, Default)]
pub struct AutocompletePopup {
    /// 当前匹配的候选清单。
    pub items: Vec<CompletionItem>,
    /// 当前高亮下标。
    pub selected: usize,
    /// 视口滚动起始下标。
    pub scroll: usize,
    /// 替换编辑器缓冲区的字节范围 `(start, end)`。
    pub replace_range: (usize, usize),
    /// 是否处于可见状态。
    pub visible: bool,
    /// 用户是否已用上下方向键在浮窗内移动选择。
    pub navigated: bool,
    /// 当前候选集合所属的语法上下文。
    pub kind: AutocompleteKind,
    /// 当前是否显示精简后的模型名称（超宽时优先隐藏厂商前缀）。
    compact_model_display: bool,
}

impl AutocompletePopup {
    /// 隐藏浮窗并清空候选。
    pub fn clear(&mut self) {
        self.items.clear();
        self.selected = 0;
        self.scroll = 0;
        self.visible = false;
        self.navigated = false;
        self.kind = AutocompleteKind::None;
        self.compact_model_display = false;
    }

    /// 上移选中项。
    pub fn select_prev(&mut self) {
        if self.items.is_empty() {
            return;
        }
        if self.selected == 0 {
            self.selected = self.items.len() - 1;
        } else {
            self.selected -= 1;
        }
        self.sync_scroll();
    }

    /// 下移选中项。
    pub fn select_next(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
        self.sync_scroll();
    }

    /// 返回当前高亮候选项。
    pub fn current(&self) -> Option<&CompletionItem> {
        self.visible
            .then(|| self.items.get(self.selected))
            .flatten()
    }

    fn sync_scroll(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + MAX_POPUP_ROWS {
            self.scroll = self.selected + 1 - MAX_POPUP_ROWS;
        }
    }

    /// 根据当前编辑文本与光标重算 `/` 命令、命令参数与 `@path` 补全候选。
    #[expect(clippy::too_many_arguments, reason = "pure autocomplete reducer")]
    pub fn recompute(
        &mut self,
        text: &str,
        cursor: usize,
        commands: &[SlashCommandItem],
        models: &[ModelOption],
        sessions: &[SessionOption],
        providers: &[String],
        files: &FileIndex,
    ) {
        let mut safe_cursor = cursor.min(text.len());
        while safe_cursor > 0 && !text.is_char_boundary(safe_cursor) {
            safe_cursor -= 1;
        }
        let prefix = &text[..safe_cursor];
        if prefix.contains('\n') && find_at_prefix(prefix).is_none() {
            self.clear();
            return;
        }

        let trimmed_start = prefix.len() - prefix.trim_start().len();
        let active_slice = &prefix[trimmed_start..];
        if !prefix.contains('\n')
            && let Some(after_slash) = active_slice.strip_prefix('/')
        {
            if !after_slash.contains(char::is_whitespace) {
                let needle = after_slash.to_ascii_lowercase();
                self.set_candidates(
                    complete_slash_commands(commands, &needle),
                    trimmed_start,
                    prefix.len(),
                    AutocompleteKind::SlashCommand,
                    false,
                );
                return;
            }

            if let Some((cmd_raw, rest)) = after_slash.split_once(char::is_whitespace) {
                let arg_part = rest.trim_start_matches(char::is_whitespace);
                if !arg_part.contains(char::is_whitespace) {
                    let arg_start = prefix.len() - arg_part.len();
                    let (candidates, compact_models) = compute_arg_candidates(
                        cmd_raw, arg_part, commands, models, sessions, providers, files,
                    );
                    self.set_candidates(
                        candidates,
                        arg_start,
                        prefix.len(),
                        AutocompleteKind::SlashArg,
                        compact_models,
                    );
                    return;
                }
            }
        }

        if let Some((at_start, needle)) = find_at_prefix(prefix) {
            self.set_candidates(
                complete_at_files(files, needle),
                at_start,
                prefix.len(),
                AutocompleteKind::AtFile,
                false,
            );
            return;
        }

        self.clear();
    }

    fn set_candidates(
        &mut self,
        items: Vec<CompletionItem>,
        start: usize,
        end: usize,
        kind: AutocompleteKind,
        compact_model_display: bool,
    ) {
        let same_context = self.visible && self.kind == kind && self.replace_range == (start, end);
        let prev_selected_key = same_context
            .then(|| {
                self.items
                    .get(self.selected)
                    .map(|it| it.replacement.clone())
            })
            .flatten();
        let prev_navigated = same_context && self.navigated;
        let prev_selected = self.selected;
        let prev_scroll = self.scroll;

        self.items = items;
        self.replace_range = (start, end);
        self.visible = !self.items.is_empty();
        if self.visible && same_context {
            self.selected = prev_selected_key
                .and_then(|key| self.items.iter().position(|it| it.replacement == key))
                .unwrap_or_else(|| prev_selected.min(self.items.len() - 1));
            self.scroll = prev_scroll.min(self.selected);
            self.navigated = prev_navigated;
        } else {
            self.selected = 0;
            self.scroll = 0;
            self.navigated = false;
        }
        self.kind = if self.visible {
            kind
        } else {
            AutocompleteKind::None
        };
        self.compact_model_display = self.visible && compact_model_display;
    }

    /// 浮窗当前所需显示行数（包含上下边框）。
    pub fn desired_height(&self) -> u16 {
        if !self.visible || self.items.is_empty() {
            return 0;
        }
        let rows = u16::try_from(self.items.len().min(MAX_POPUP_ROWS)).unwrap_or(8);
        rows.saturating_add(2)
    }

    /// 渲染浮窗内容到指定区域。
    pub fn render(&self, area: Rect, buf: &mut Buffer, theme: &ThemePalette) {
        if !self.visible || self.items.is_empty() || area.height < 3 || area.width < 12 {
            return;
        }
        let box_w = usize::from(area.width);
        let inner_w = box_w.saturating_sub(4);
        let visible_rows = usize::from(area.height.saturating_sub(2)).min(self.items.len());
        let mut effective_scroll = self.scroll;
        if visible_rows > 0 {
            if self.selected < effective_scroll {
                effective_scroll = self.selected;
            } else if self.selected >= effective_scroll + visible_rows {
                effective_scroll = self.selected + 1 - visible_rows;
            }
        }
        let title = truncate_str_to_width(
            &format!(" completions ({}/{}) ", self.selected + 1, self.items.len()),
            box_w.saturating_sub(2),
        );
        let fill = box_w
            .saturating_sub(2)
            .saturating_sub(display_width(&title));
        Line::from(vec![
            Span::styled(" ", theme.border_focus),
            Span::styled(title, theme.info),
            Span::styled(" ".repeat(fill), theme.border_focus),
            Span::styled(" ", theme.border_focus),
        ])
        .render(Rect::new(area.x, area.y, area.width, 1), buf);

        for row in 0..visible_rows {
            let idx = effective_scroll + row;
            let Some(item) = self.items.get(idx) else {
                break;
            };
            let row_y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(row).unwrap_or(0));
            self.render_item_row(
                item,
                idx == self.selected,
                inner_w,
                Rect::new(area.x, row_y, area.width, 1),
                buf,
                theme,
            );
        }

        let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));
        let hint = truncate_str_to_width(
            " ↑/↓ move · Enter select · Tab complete · Esc dismiss ",
            box_w,
        );
        let fill_bot = box_w.saturating_sub(display_width(&hint));
        Line::from(vec![
            Span::styled(hint, theme.dim),
            Span::styled(" ".repeat(fill_bot), theme.border_focus),
        ])
        .render(Rect::new(area.x, bottom_y, area.width, 1), buf);
    }

    fn render_item_row(
        &self,
        item: &CompletionItem,
        is_sel: bool,
        inner_w: usize,
        row_rect: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) {
        let base_style = if is_sel {
            theme.selection
        } else {
            theme.normal
        };
        let hl_style = if is_sel {
            theme.selection
        } else {
            theme.match_highlight
        };
        let desc_style = if is_sel { theme.selection } else { theme.dim };

        let left_budget = (inner_w / 2).max(16).min(inner_w);
        let mut shifted_indices: Option<Vec<usize>> = None;
        let mut display_text = item.display.as_str();
        if self.compact_model_display
            && display_width(display_text) > left_budget
            && let Some((prefix_chars, short_model)) = strip_model_vendor(display_text)
        {
            display_text = short_model;
            shifted_indices = Some(
                item.match_indices
                    .iter()
                    .filter_map(|&i| i.checked_sub(prefix_chars))
                    .collect(),
            );
        }
        let mut left_spans = highlight_matched_str(
            display_text,
            shifted_indices.as_deref().unwrap_or(&item.match_indices),
            base_style,
            hl_style,
            left_budget,
        );
        let left_w: usize = left_spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();

        let mut spans = vec![Span::styled("  ", theme.border_focus)];
        spans.append(&mut left_spans);

        let right_budget = inner_w.saturating_sub(left_w).saturating_sub(2);
        if right_budget > 4 && !item.description.is_empty() {
            spans.push(Span::styled("  ", base_style));
            let desc = truncate_str_to_width(&item.description, right_budget);
            let used = left_w + 2 + display_width(&desc);
            spans.push(Span::styled(desc, desc_style));
            let pad = inner_w.saturating_sub(used);
            if pad > 0 {
                spans.push(Span::styled(" ".repeat(pad), base_style));
            }
        } else {
            let pad = inner_w.saturating_sub(left_w);
            if pad > 0 {
                spans.push(Span::styled(" ".repeat(pad), base_style));
            }
        }
        spans.push(Span::styled("  ", theme.border_focus));
        Line::from(spans).render(row_rect, buf);
    }
}

fn complete_slash_commands(commands: &[SlashCommandItem], needle: &str) -> Vec<CompletionItem> {
    let mut scored: Vec<(i32, CompletionItem)> = commands
        .iter()
        .filter_map(|cmd| {
            let hint = cmd
                .arg_hint
                .as_deref()
                .map_or_else(String::new, |h| format!(" {h}"));
            let base_desc = format!("{hint} {}", cmd.summary).trim().to_owned();
            if let Some((score, idxs)) = fuzzy_score(&cmd.name, needle) {
                // 偏移 +1 跳过前导 '/'
                let shifted = idxs.into_iter().map(|i| i + 1).collect();
                return Some((
                    score,
                    CompletionItem {
                        display: format!("/{}", cmd.name),
                        replacement: format!("/{}", cmd.name),
                        description: base_desc,
                        match_indices: shifted,
                        append_space: cmd.arg_hint.is_some(),
                        continues_input: false,
                    },
                ));
            }
            let (best_alias, alias_score) = cmd
                .aliases
                .iter()
                .filter_map(|alias| fuzzy_score(alias, needle).map(|(s, _)| (alias, s)))
                .max_by_key(|(_, s)| *s)?;
            Some((
                alias_score.saturating_sub(1),
                CompletionItem {
                    display: format!("/{}", cmd.name),
                    replacement: format!("/{}", cmd.name),
                    description: if base_desc.is_empty() {
                        format!("alias /{best_alias}")
                    } else {
                        format!("(/{best_alias}) {base_desc}")
                    },
                    match_indices: Vec::new(),
                    append_space: cmd.arg_hint.is_some(),
                    continues_input: false,
                },
            ))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.display.cmp(&b.1.display)));
    scored.into_iter().take(60).map(|(_, it)| it).collect()
}

fn complete_at_files(files: &FileIndex, needle: &str) -> Vec<CompletionItem> {
    let mut scored: Vec<(i32, CompletionItem)> = files
        .files
        .iter()
        .filter_map(|path| {
            let (score, idxs) = fuzzy_score(path, needle)?;
            let shifted = idxs.into_iter().map(|i| i + 1).collect();
            let replacement = if path.chars().any(char::is_whitespace) {
                format!("@\"{path}\"")
            } else {
                format!("@{path}")
            };
            Some((
                score,
                CompletionItem {
                    display: format!("@{path}"),
                    replacement,
                    description: if path.ends_with('/') { "dir" } else { "file" }.to_owned(),
                    match_indices: shifted,
                    append_space: !path.ends_with('/'),
                    continues_input: true,
                },
            ))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.display.cmp(&b.1.display)));
    scored.into_iter().take(60).map(|(_, it)| it).collect()
}

fn find_at_prefix(before_cursor: &str) -> Option<(usize, &str)> {
    let at_idx = before_cursor.rfind('@')?;
    if at_idx > 0 {
        let prev = before_cursor[..at_idx].chars().next_back()?;
        if !prev.is_whitespace() && !matches!(prev, '(' | '[' | '"') {
            return None;
        }
    }
    let after = &before_cursor[at_idx + 1..];
    if after.chars().any(char::is_whitespace) {
        return None;
    }
    Some((at_idx, after))
}

fn compute_arg_candidates(
    cmd_raw: &str,
    arg_prefix: &str,
    commands: &[SlashCommandItem],
    models: &[ModelOption],
    sessions: &[SessionOption],
    providers: &[String],
    files: &FileIndex,
) -> (Vec<CompletionItem>, bool) {
    let key = cmd_raw.to_ascii_lowercase();
    let Some(cmd) = commands
        .iter()
        .find(|c| c.name == key || c.aliases.iter().any(|a| a == &key))
    else {
        return (Vec::new(), false);
    };
    let needle = arg_prefix.to_ascii_lowercase();
    match cmd.completer {
        SlashCompleterKind::ProviderId => (complete_provider_ids(providers, &needle), false),
        SlashCompleterKind::CommandName => (complete_command_names(commands, &needle), false),
        SlashCompleterKind::ModelId => (complete_model_ids(models, &needle), true),
        SlashCompleterKind::SessionId => (complete_session_ids(sessions, &needle), false),
        SlashCompleterKind::PlanArg => {
            let mut out = filter_static_choices(
                &[("off", "Exit Plan mode"), ("exit", "Exit Plan mode")],
                &needle,
            );
            out.extend(complete_file_items(files, &needle));
            (out, false)
        }
        SlashCompleterKind::FilePath => (complete_file_items(files, &needle), false),
        SlashCompleterKind::None => (Vec::new(), false),
        other => (static_arg_candidates(other, &needle), false),
    }
}

fn static_arg_candidates(completer: SlashCompleterKind, needle: &str) -> Vec<CompletionItem> {
    match completer {
        SlashCompleterKind::PolicyMode => filter_static_choices(
            &[
                ("standard", "Ask on write & shell"),
                ("plan", "Read-only planning mode"),
                ("auto-edit", "Auto-approve workspace edits"),
                ("bypass-approvals", "Skip Ask prompts (keep Deny)"),
                ("dangerously-bypass-all", "Skip soft Deny (keep HardDeny)"),
            ],
            needle,
        ),
        SlashCompleterKind::Effort => filter_static_choices(
            &[
                ("low", "Low thinking budget"),
                ("medium", "Balanced thinking budget"),
                ("high", "Deep reasoning budget"),
                ("xhigh", "Extra-high reasoning"),
                ("max", "Maximum reasoning depth"),
                ("off", "Disable thinking"),
            ],
            needle,
        ),
        SlashCompleterKind::PermissionsAction => filter_choices_with_cont(
            &[
                ("list", "Inspect rules & session approvals", false),
                ("add", "Add a persistent permission rule", true),
                ("remove", "Remove a persistent permission rule", true),
                ("reset", "Clear session tool approvals", false),
            ],
            needle,
        ),
        SlashCompleterKind::MemoryAction => filter_static_choices(
            &[
                ("list", "List discovered instruction files"),
                ("reload", "Rescan memory & custom commands"),
            ],
            needle,
        ),
        SlashCompleterKind::ReviewFlag => filter_choices_with_cont(
            &[
                ("--uncommitted", "Review staged & unstaged changes", false),
                ("--base", "Review diff against base branch", true),
                ("--commit", "Review a specific commit SHA", true),
            ],
            needle,
        ),
        SlashCompleterKind::ModelsAction => filter_choices_with_cont(
            &[
                ("list", "List catalog models", false),
                ("show", "Inspect details of a model", true),
                ("sync", "Sync models.dev catalog online", false),
            ],
            needle,
        ),
        SlashCompleterKind::ConfigAction => filter_static_choices(
            &[
                ("show", "Show effective redacted configuration"),
                ("path", "Show config, auth, and session paths"),
                ("edit", "Open interactive /settings editor"),
                ("reload", "Reload config.toml & auth.json from disk"),
            ],
            needle,
        ),
        SlashCompleterKind::DoctorAction => filter_static_choices(
            &[
                ("report", "Print diagnostics report to transcript"),
                ("fix", "Run safe automatic repairs"),
            ],
            needle,
        ),
        SlashCompleterKind::SessionsAction => filter_choices_with_cont(
            &[
                ("all", "List sessions across all workspaces", false),
                ("show", "Inspect entries in a saved session", true),
                ("delete", "Delete a saved session", true),
            ],
            needle,
        ),
        SlashCompleterKind::FullscreenArg => filter_static_choices(
            &[
                ("toggle", "Switch between Inline and Fullscreen"),
                ("on", "Enter interactive Fullscreen workspace"),
                ("off", "Return to Inline scrollback mode"),
            ],
            needle,
        ),
        SlashCompleterKind::StatusBarArg => filter_static_choices(
            &[
                ("edit", "Open interactive status bar customizer"),
                ("balanced", "Balanced 1-row bar + Effort dots"),
                ("rich", "Rich 2-row workspace, Git & token bar"),
                ("minimal", "Minimal 1-row ring chart"),
                ("compact", "Compact dots + stacked token bar"),
                ("reset", "Restore default Balanced layout"),
            ],
            needle,
        ),
        _ => Vec::new(),
    }
}

fn complete_provider_ids(providers: &[String], needle: &str) -> Vec<CompletionItem> {
    let mut source: Vec<&str> = if providers.is_empty() {
        vec!["anthropic", "openai", "deepseek", "openrouter"]
    } else {
        providers.iter().map(String::as_str).collect()
    };
    source.sort_unstable();
    source.dedup();
    let mut scored: Vec<(i32, usize, CompletionItem)> = source
        .into_iter()
        .enumerate()
        .filter_map(|(idx, p)| {
            let (score, idxs) = fuzzy_score(p, needle)?;
            Some((
                score,
                idx,
                CompletionItem {
                    display: p.to_owned(),
                    replacement: p.to_owned(),
                    description: "provider".to_owned(),
                    match_indices: idxs,
                    append_space: false,
                    continues_input: false,
                },
            ))
        })
        .collect();
    if !needle.is_empty() {
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    scored.into_iter().map(|(_, _, it)| it).collect()
}

fn filter_static_choices(choices: &[(&str, &str)], needle: &str) -> Vec<CompletionItem> {
    let mut scored: Vec<(i32, usize, CompletionItem)> = choices
        .iter()
        .enumerate()
        .filter_map(|(idx, (choice, desc))| {
            let (score, idxs) = fuzzy_score(choice, needle)?;
            Some((
                score,
                idx,
                CompletionItem {
                    display: (*choice).to_owned(),
                    replacement: (*choice).to_owned(),
                    description: (*desc).to_owned(),
                    match_indices: idxs,
                    append_space: false,
                    continues_input: false,
                },
            ))
        })
        .collect();
    if !needle.is_empty() {
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    scored.into_iter().map(|(_, _, it)| it).collect()
}

fn filter_choices_with_cont(choices: &[(&str, &str, bool)], needle: &str) -> Vec<CompletionItem> {
    let mut scored: Vec<(i32, usize, CompletionItem)> = choices
        .iter()
        .enumerate()
        .filter_map(|(idx, (choice, desc, cont))| {
            let (score, idxs) = fuzzy_score(choice, needle)?;
            Some((
                score,
                idx,
                CompletionItem {
                    display: (*choice).to_owned(),
                    replacement: (*choice).to_owned(),
                    description: (*desc).to_owned(),
                    match_indices: idxs,
                    append_space: *cont,
                    continues_input: *cont,
                },
            ))
        })
        .collect();
    if !needle.is_empty() {
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    scored.into_iter().map(|(_, _, it)| it).collect()
}

fn complete_command_names(commands: &[SlashCommandItem], needle: &str) -> Vec<CompletionItem> {
    let mut scored: Vec<(i32, CompletionItem)> = commands
        .iter()
        .filter_map(|c| {
            let (score, idxs) = fuzzy_score(&c.name, needle)?;
            Some((
                score,
                CompletionItem {
                    display: c.name.clone(),
                    replacement: c.name.clone(),
                    description: c.summary.clone(),
                    match_indices: idxs,
                    append_space: false,
                    continues_input: false,
                },
            ))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.display.cmp(&b.1.display)));
    scored.into_iter().take(40).map(|(_, it)| it).collect()
}

fn needs_model_provider_prefix(models: &[ModelOption], m: &ModelOption) -> bool {
    let duplicate_id = models
        .iter()
        .filter(|other| other.model_id == m.model_id)
        .count()
        > 1;
    if duplicate_id {
        return true;
    }
    let lower = m.model_id.to_ascii_lowercase();
    let inferred = if lower.starts_with("claude-") {
        "anthropic"
    } else if lower.starts_with("gpt-")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || lower.starts_with("chatgpt-")
    {
        "openai"
    } else if lower.starts_with("deepseek-") {
        "deepseek"
    } else {
        return false;
    };
    m.provider_id != inferred
}

fn complete_model_ids(models: &[ModelOption], needle: &str) -> Vec<CompletionItem> {
    let by_provider = needle.contains('/');
    let mut scored: Vec<(i32, CompletionItem)> = models
        .iter()
        .filter(|m| m.auth_ready)
        .filter_map(|m| {
            let qualified = format!("{}/{}", m.provider_id, m.model_id);
            let match_target = if by_provider { &qualified } else { &m.model_id };
            let (score, idxs) = fuzzy_score(match_target, needle)?;
            let needs_prefix = by_provider || needs_model_provider_prefix(models, m);
            let insertion = if needs_prefix {
                qualified.clone()
            } else {
                m.model_id.clone()
            };
            let (display, display_idxs) = if !by_provider && needs_prefix {
                let offset = m.provider_id.len() + 1;
                (
                    qualified.clone(),
                    idxs.into_iter().map(|i| i + offset).collect(),
                )
            } else {
                (insertion.clone(), idxs)
            };
            Some((
                score,
                CompletionItem {
                    display,
                    replacement: insertion,
                    description: format!("{} · {}k ctx", m.provider_id, m.context_window / 1000),
                    match_indices: display_idxs,
                    append_space: false,
                    continues_input: false,
                },
            ))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.display.cmp(&b.1.display)));
    scored.into_iter().take(40).map(|(_, it)| it).collect()
}

fn complete_session_ids(sessions: &[SessionOption], needle: &str) -> Vec<CompletionItem> {
    let mut scored: Vec<(i32, usize, CompletionItem)> = sessions
        .iter()
        .enumerate()
        .filter_map(|(idx, s)| {
            let sid = s.id.to_string();
            let short = &sid[..sid.len().min(8)];
            let (score, idxs) = fuzzy_score(&sid, needle)?;
            Some((
                score,
                idx + 1,
                CompletionItem {
                    display: short.to_owned(),
                    replacement: short.to_owned(),
                    description: s
                        .title
                        .clone()
                        .unwrap_or_else(|| format!("{} ({} entries)", s.model, s.entry_count)),
                    match_indices: idxs,
                    append_space: false,
                    continues_input: false,
                },
            ))
        })
        .collect();
    if let Some((score, idxs)) = fuzzy_score("last", needle) {
        scored.insert(
            0,
            (
                score,
                0,
                CompletionItem {
                    display: "last".to_owned(),
                    replacement: "last".to_owned(),
                    description: "Latest session in workspace".to_owned(),
                    match_indices: idxs,
                    append_space: false,
                    continues_input: false,
                },
            ),
        );
    }
    if !needle.is_empty() {
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    scored.into_iter().map(|(_, _, it)| it).collect()
}

fn complete_file_items(files: &FileIndex, needle: &str) -> Vec<CompletionItem> {
    let mut scored: Vec<(i32, CompletionItem)> = files
        .files
        .iter()
        .filter_map(|path| {
            let (score, idxs) = fuzzy_score(path, needle)?;
            let is_dir = path.ends_with('/');
            Some((
                score,
                CompletionItem {
                    display: path.clone(),
                    replacement: path.clone(),
                    description: if is_dir { "dir" } else { "file" }.to_owned(),
                    match_indices: idxs,
                    append_space: false,
                    continues_input: is_dir,
                },
            ))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.display.cmp(&b.1.display)));
    scored.into_iter().take(40).map(|(_, it)| it).collect()
}

fn highlight_matched_str(
    text: &str,
    match_indices: &[usize],
    base_style: Style,
    hl_style: Style,
    max_width: usize,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let fits = display_width(text) <= max_width;
    if !fits && max_width == 1 {
        return vec![Span::styled("…", base_style)];
    }

    let budget = if fits {
        max_width
    } else {
        max_width.saturating_sub(1)
    };
    let mut spans = Vec::new();
    let mut cur = String::new();
    let mut cur_hl = false;
    let mut width = 0usize;

    for (idx, ch) in text.chars().enumerate() {
        let cw = crate::wrap::char_display_width(ch);
        if width.saturating_add(cw) > budget {
            if !cur.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut cur),
                    if cur_hl { hl_style } else { base_style },
                ));
            }
            if !fits {
                spans.push(Span::styled("…", base_style));
            }
            return spans;
        }
        let is_hl = match_indices.contains(&idx);
        if is_hl != cur_hl && !cur.is_empty() {
            spans.push(Span::styled(
                std::mem::take(&mut cur),
                if cur_hl { hl_style } else { base_style },
            ));
        }
        cur_hl = is_hl;
        cur.push(ch);
        width = width.saturating_add(cw);
    }
    if !cur.is_empty() {
        spans.push(Span::styled(
            cur,
            if cur_hl { hl_style } else { base_style },
        ));
    }
    spans
}

/// 挂起的工具人工审批请求条目。
#[derive(Debug, Clone)]
pub struct PendingApproval {
    /// 所属 Turn ID。
    pub turn_id: TurnId,
    /// 调用 ID。
    pub call_id: ToolCallId,
    /// 工具名称。
    pub tool_name: String,
    /// 提议的入参 JSON。
    pub input: Value,
    /// 安全能力分类。
    pub capability: CapabilityKind,
    /// 触发确认的原因。
    pub reason: String,
}

impl PendingApproval {
    /// 是否为受细粒度命令前缀约束的 Shell 执行类工具。
    pub fn is_shell_tool(&self) -> bool {
        matches!(self.tool_name.as_str(), "shell_exec" | "shell_bg_start")
    }

    /// 计算 `[s]` 会话级放行按钮对应的安全决议；复合/联网/解释器 Shell 命令返回 `None`（禁用）。
    pub fn session_approval_decision(&self) -> Option<medal_protocol::ApprovalDecision> {
        if self.is_shell_tool() {
            medal_core::suggest_session_approval_scope(&self.tool_name, &self.input).map(
                |pattern| medal_protocol::ApprovalDecision::ApprovePatternForSession { pattern },
            )
        } else {
            Some(medal_protocol::ApprovalDecision::ApproveForSession)
        }
    }

    /// 返回 Shell 工具对应的细粒度作用域标签（例如 `Some("cargo test *")`）。
    pub fn session_scope_pattern(&self) -> Option<String> {
        if self.is_shell_tool() {
            medal_core::suggest_session_approval_scope(&self.tool_name, &self.input)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
struct ApprovalPreviewCache {
    call_id: ToolCallId,
    width: u16,
    lines: Vec<Line<'static>>,
}

/// 审批内联覆盖层状态（支持并发工具多请求 FIFO 排队、滚动预览、风险分级与鼠标交互）。
#[derive(Debug, Clone, Default)]
pub struct ApprovalOverlayState {
    /// 排队中的待审批请求。
    pub queue: VecDeque<PendingApproval>,
    /// 当前选中按钮 (`0=once`, `1=session`, `2=auto-edit`, `3=deny`)。
    pub selected: usize,
    /// 是否正在输入拒绝理由。
    pub editing_reason: bool,
    /// 用户输入的拒绝理由草稿。
    pub reason_input: String,
    /// 拒绝理由光标字节偏移。
    pub(crate) reason_cursor: usize,
    /// 在覆盖其他浮窗弹出审批时，防止正在输入中的快捷键瞬间误确认的解锁 tick 阈值。
    pub hotkeys_armed_after_tick: u64,
    /// 预览滚动顶行偏移（行数）。
    preview_scroll: std::cell::Cell<usize>,
    /// 最近一次渲染时的 `(总预览行数, 可视预览行数)`。
    preview_meta: std::cell::Cell<(usize, usize)>,
    /// 最近一次渲染的 4 个选项命中矩形（`0=once`, `1=session`, `2=auto-edit`, `3=deny`）。
    last_option_rects: std::cell::Cell<[Rect; 4]>,
    preview_cache: std::cell::RefCell<Option<ApprovalPreviewCache>>,
}

impl ApprovalOverlayState {
    /// 推入一条待审批请求。
    pub fn push(&mut self, req: PendingApproval) {
        self.queue.push_back(req);
    }

    /// 取出当前队首审批请求并复位本地光标态。
    pub fn pop_front(&mut self) -> Option<PendingApproval> {
        let item = self.queue.pop_front();
        self.selected = 0;
        self.editing_reason = false;
        self.reason_input.clear();
        self.reason_cursor = 0;
        self.hotkeys_armed_after_tick = 0;
        self.preview_scroll.set(0);
        self.preview_meta.set((0, 0));
        self.last_option_rects.set([Rect::ZERO; 4]);
        *self.preview_cache.borrow_mut() = None;
        item
    }

    pub(crate) fn page_preview(&self, forward: bool) {
        let (total, visible) = self.preview_meta.get();
        let step = visible.max(1);
        let max_s = total.saturating_sub(visible);
        let cur = self.preview_scroll.get().min(max_s);
        let next = if forward {
            cur.saturating_add(step).min(max_s)
        } else {
            cur.saturating_sub(step)
        };
        self.preview_scroll.set(next);
    }

    pub(crate) fn scroll_preview(&self, delta: isize) -> bool {
        let (total, visible) = self.preview_meta.get();
        if visible == 0 || total <= visible {
            return false;
        }
        let max_s = total.saturating_sub(visible);
        let cur = self.preview_scroll.get().min(max_s);
        let next = if delta >= 0 {
            cur.saturating_add(delta.unsigned_abs()).min(max_s)
        } else {
            cur.saturating_sub(delta.unsigned_abs())
        };
        if next == cur {
            return false;
        }
        self.preview_scroll.set(next);
        true
    }

    pub(crate) fn hit_test_option(&self, col: u16, row: u16) -> Option<usize> {
        let rects = self.last_option_rects.get();
        rects.iter().position(|r| {
            r.width > 0
                && r.height > 0
                && col >= r.x
                && col < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y.saturating_add(r.height)
        })
    }

    fn ensure_preview_cache(&self, req: &PendingApproval, width: u16, theme: &ThemePalette) {
        let hit = self
            .preview_cache
            .borrow()
            .as_ref()
            .is_some_and(|c| c.call_id == req.call_id && c.width == width);
        if hit {
            return;
        }
        let lines = build_approval_preview_lines(req, width, theme);
        *self.preview_cache.borrow_mut() = Some(ApprovalPreviewCache {
            call_id: req.call_id.clone(),
            width,
            lines,
        });
    }

    /// 返回队首待审请求只读引用。
    pub fn front(&self) -> Option<&PendingApproval> {
        self.queue.front()
    }

    /// 审批卡片所需渲染高度（大屏优先展示纵向选项说明与充裕预览，矮终端优雅降级且严格不超 `max_height`）。
    pub fn desired_height(&self, width: u16, max_height: u16, theme: &ThemePalette) -> u16 {
        let Some(req) = self.front() else {
            return 0;
        };
        if max_height == 0 {
            return 0;
        }
        self.ensure_preview_cache(req, width, theme);
        let raw_preview = self
            .preview_cache
            .borrow()
            .as_ref()
            .map_or(0, |c| c.lines.len());
        if !self.editing_reason && max_height >= 11 {
            if raw_preview == 0 {
                // 顶栏(1) + 摘要(1) + 4个纵向选项(4) + 底提示(1) = 7
                return 7u16.min(max_height);
            }
            // 顶栏(1) + 摘要(1) + 预览顶线(1) + 预览(<=10) + 预览底线(1) + 4个纵向选项(4) + 底提示(1)
            let total = 9usize.saturating_add(raw_preview.min(10));
            return u16::try_from(total)
                .unwrap_or(max_height)
                .clamp(11, max_height);
        }
        let preview_lines = raw_preview.min(6);
        let chrome = if self.editing_reason { 6usize } else { 4usize };
        let total = chrome.saturating_add(preview_lines);
        let min_h = 7u16.min(max_height);
        u16::try_from(total)
            .unwrap_or(max_height)
            .clamp(min_h, max_height)
    }

    /// 渲染审批卡片并返回（当输入拒绝理由时）硬件光标相对坐标。
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        read_only: bool,
    ) -> Option<(u16, u16)> {
        self.render_with_lock(area, buf, theme, read_only, false)
    }

    /// 渲染审批卡片并展示热键安全解锁保护提示。
    pub fn render_with_lock(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        read_only: bool,
        hotkeys_locked: bool,
    ) -> Option<(u16, u16)> {
        let req = self.front()?;
        self.last_option_rects.set([Rect::ZERO; 4]);
        if area.width < 16 || area.height < 3 {
            return None;
        }
        if area.height < 6 {
            self.preview_meta.set((0, 0));
            render_compact_approval(req, area, buf, theme, read_only);
            return None;
        }

        let risk_style = approval_risk_style(req, theme);
        let rail = Span::styled("▎ ", risk_style);
        let inner_w = usize::from(area.width).saturating_sub(2);
        self.ensure_preview_cache(req, area.width, theme);
        let preview_empty = self
            .preview_cache
            .borrow()
            .as_ref()
            .is_none_or(|c| c.lines.is_empty());
        let vertical_opts =
            !self.editing_reason && (area.height >= 11 || (preview_empty && area.height >= 7));

        // 1. 顶栏：风险图标 + 队列进度 + 能力/联网徽标
        render_approval_header_row(
            req,
            self.queue.len(),
            hotkeys_locked,
            Rect::new(area.x, area.y, area.width, 1),
            inner_w,
            &rail,
            risk_style,
            buf,
            theme,
        );

        // 2. 目标摘要与原因行
        render_approval_target_row(
            req,
            Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
            inner_w,
            &rail,
            buf,
            theme,
        );

        let (opts_rows, footer_rows, reason_rows) = if self.editing_reason {
            (1u16, 1u16, 2u16)
        } else if vertical_opts {
            (4u16, 1u16, 0u16)
        } else {
            (1u16, 1u16, 0u16)
        };
        let fixed_chrome = 2u16
            .saturating_add(opts_rows)
            .saturating_add(footer_rows)
            .saturating_add(reason_rows);
        let raw_middle = usize::from(area.height.saturating_sub(fixed_chrome));

        // 大屏且有充裕中间区时绘制上下柔和细分隔线；矮终端不浪费行高
        let use_hairlines = vertical_opts && raw_middle >= 3;
        let avail_preview = if use_hairlines {
            raw_middle.saturating_sub(2)
        } else {
            raw_middle
        };

        // 3. 预览滚动区
        let (preview_total, preview_start, preview_end) = self.render_preview_section(
            req,
            area,
            inner_w,
            &rail,
            use_hairlines,
            avail_preview,
            buf,
            theme,
        );

        // 4. 可选拒绝理由输入行与操作选项区
        let (cursor_pos, opt_rects) = self.render_action_section(
            req,
            area,
            inner_w,
            &rail,
            vertical_opts,
            opts_rows,
            footer_rows,
            reason_rows,
            read_only,
            buf,
            theme,
        );
        self.last_option_rects.set(opt_rects);

        // 5. 底部快捷键提示行（超屏预览时显式展示页/行位置与 PgUp/PgDn）
        let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));
        render_approval_footer_row(
            Rect::new(area.x, bottom_y, area.width, 1),
            self.editing_reason,
            preview_total,
            preview_start,
            preview_end,
            buf,
            theme,
        );

        cursor_pos
    }

    #[expect(clippy::too_many_arguments, reason = "internal approval action helper")]
    fn render_action_section(
        &self,
        req: &PendingApproval,
        area: Rect,
        inner_w: usize,
        rail: &Span<'static>,
        vertical_opts: bool,
        opts_rows: u16,
        footer_rows: u16,
        reason_rows: u16,
        read_only: bool,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> (Option<(u16, u16)>, [Rect; 4]) {
        let session_enabled = req.session_approval_decision().is_some();
        let session_scope = req.session_scope_pattern();
        let mut cur_y = area
            .y
            .saturating_add(area.height)
            .saturating_sub(footer_rows)
            .saturating_sub(opts_rows)
            .saturating_sub(reason_rows);
        let cursor_pos = self.editing_reason.then(|| {
            render_approval_hairline(
                Rect::new(area.x, cur_y, area.width, 1),
                inner_w,
                rail,
                "",
                buf,
                theme,
            );
            cur_y = cur_y.saturating_add(1);
            let pos = render_deny_reason_row(
                &self.reason_input,
                Rect::new(area.x, cur_y, area.width, 1),
                inner_w,
                rail,
                buf,
                theme,
            );
            cur_y = cur_y.saturating_add(1);
            pos
        });
        let opt_rects = if vertical_opts {
            render_approval_options_vertical(
                self.selected,
                read_only,
                session_enabled,
                session_scope.as_deref(),
                Rect::new(area.x, cur_y, area.width, opts_rows),
                inner_w,
                rail,
                buf,
                theme,
            )
        } else {
            render_approval_options_row(
                self.selected,
                read_only,
                session_enabled,
                session_scope.as_deref(),
                Rect::new(area.x, cur_y, area.width, 1),
                inner_w,
                rail,
                buf,
                theme,
            )
        };
        (cursor_pos, opt_rects)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal approval preview helper"
    )]
    fn render_preview_section(
        &self,
        req: &PendingApproval,
        area: Rect,
        inner_w: usize,
        rail: &Span<'static>,
        use_hairlines: bool,
        avail_preview: usize,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> (usize, usize, usize) {
        if avail_preview == 0 {
            self.preview_meta.set((0, 0));
            return (0, 0, 0);
        }
        self.ensure_preview_cache(req, area.width, theme);
        let cache = self.preview_cache.borrow();
        let preview = cache.as_ref().map_or(&[][..], |c| c.lines.as_slice());
        let total = preview.len();
        let max_s = total.saturating_sub(avail_preview);
        let start = self.preview_scroll.get().min(max_s);
        self.preview_scroll.set(start);
        self.preview_meta.set((total, avail_preview));
        let end = start.saturating_add(avail_preview).min(total);

        let mut cur_y = area.y.saturating_add(2);
        if use_hairlines {
            let badge = if total > avail_preview {
                format!(" {}-{}/{} ", start + 1, end, total)
            } else {
                String::new()
            };
            render_approval_hairline(
                Rect::new(area.x, cur_y, area.width, 1),
                inner_w,
                rail,
                &badge,
                buf,
                theme,
            );
            cur_y = cur_y.saturating_add(1);
        }
        for row in 0..avail_preview {
            let y = cur_y.saturating_add(u16::try_from(row).unwrap_or(0));
            render_approval_preview_row(
                Rect::new(area.x, y, area.width, 1),
                inner_w,
                rail,
                preview.get(start + row),
                buf,
                theme,
            );
        }
        if use_hairlines {
            let bot_sep_y = cur_y.saturating_add(u16::try_from(avail_preview).unwrap_or(0));
            render_approval_hairline(
                Rect::new(area.x, bot_sep_y, area.width, 1),
                inner_w,
                rail,
                "",
                buf,
                theme,
            );
        }
        (total, start, end)
    }
}

fn approval_risk_style(req: &PendingApproval, theme: &ThemePalette) -> Style {
    let allow_net = req
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if allow_net || matches!(req.capability, CapabilityKind::Network) {
        theme.error
    } else if matches!(req.capability, CapabilityKind::ProcessExec) {
        theme.warn
    } else {
        theme.info
    }
}

#[expect(clippy::too_many_arguments, reason = "internal approval header helper")]
fn render_approval_header_row(
    req: &PendingApproval,
    queue_len: usize,
    hotkeys_locked: bool,
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    risk_style: Style,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let queue_badge = if queue_len > 1 {
        format!(" (1/{queue_len})")
    } else {
        String::new()
    };
    let allow_net = req
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cap_label = if hotkeys_locked {
        format!("{:?} · unlocking…", req.capability)
    } else if allow_net {
        format!("{:?} · NET", req.capability)
    } else {
        format!("{:?}", req.capability)
    };
    let cap_w = display_width(&cap_label);
    let title = format!("⚠ Approval Required{queue_badge}");
    let title_budget = inner_w.saturating_sub(cap_w.saturating_add(2)).max(12);
    let clipped_title = truncate_str_to_width(&title, title_budget);
    let used = display_width(&clipped_title);
    let mut spans = vec![rail.clone(), Span::styled(clipped_title, risk_style)];
    if used.saturating_add(cap_w).saturating_add(1) <= inner_w {
        let gap = inner_w.saturating_sub(used).saturating_sub(cap_w);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            cap_label,
            if allow_net { theme.error } else { theme.dim },
        ));
    }
    Line::from(spans).render(row_rect, buf);
}

fn render_approval_target_row(
    req: &PendingApproval,
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let header = escape_untrusted_text(&format_tool_header(&req.tool_name, Some(&req.input)));
    let reason = escape_untrusted_text(&req.reason);
    let mut content_spans = Vec::new();
    if let Some((verb, rest)) = header.split_once('(') {
        content_spans.push(Span::styled(verb.to_owned(), theme.accent));
        content_spans.push(Span::styled(format!("({rest}"), theme.bold));
    } else {
        content_spans.push(Span::styled(header, theme.bold));
    }
    if !reason.trim().is_empty() {
        content_spans.push(Span::styled(format!("  {reason}"), theme.dim));
    }
    let clipped = truncate_line_to_width(
        &Line::from(content_spans),
        u16::try_from(inner_w).unwrap_or(u16::MAX),
    );
    let mut spans = vec![rail.clone()];
    spans.extend(clipped.spans);
    Line::from(spans).render(row_rect, buf);
}

fn render_approval_hairline(
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    badge: &str,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let bw = display_width(badge);
    let left_len = inner_w.saturating_sub(bw).saturating_sub(3);
    let right_len = inner_w.saturating_sub(left_len).saturating_sub(bw);
    let mut spans = vec![
        rail.clone(),
        Span::styled("─".repeat(left_len), theme.divider),
    ];
    if !badge.is_empty() {
        spans.push(Span::styled(badge.to_owned(), theme.dim));
    }
    if right_len > 0 {
        spans.push(Span::styled("─".repeat(right_len), theme.divider));
    }
    Line::from(spans).render(row_rect, buf);
}

fn render_approval_preview_row(
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    line_opt: Option<&Line<'static>>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let mut spans = vec![rail.clone(), Span::styled("│ ", theme.divider)];
    let content_w = inner_w.saturating_sub(2);
    if let Some(line) = line_opt {
        let clipped = truncate_line_to_width(line, u16::try_from(content_w).unwrap_or(u16::MAX));
        spans.extend(clipped.spans);
    }
    Line::from(spans).render(row_rect, buf);
}

fn render_compact_approval(
    req: &PendingApproval,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    read_only: bool,
) {
    let w = usize::from(area.width);
    let header = escape_untrusted_text(&format_tool_header(&req.tool_name, Some(&req.input)));
    let row0 = truncate_str_to_width(&format!("▎ ⚠ Approval Required: {header}"), w);
    Line::from(Span::styled(row0, theme.warn))
        .render(Rect::new(area.x, area.y, area.width, 1), buf);
    let actions = if read_only {
        "  [y] once  [s] session  [n] deny "
    } else {
        "  [y] once  [s] sess  [e] auto  [n] deny "
    };
    Line::from(Span::styled(truncate_str_to_width(actions, w), theme.bold)).render(
        Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
        buf,
    );
}

fn render_deny_reason_row(
    reason: &str,
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) -> (u16, u16) {
    let prefix = "Deny reason › ";
    let clipped_val = truncate_str_to_width(reason, inner_w.saturating_sub(display_width(prefix)));
    let pad = inner_w
        .saturating_sub(display_width(prefix))
        .saturating_sub(display_width(&clipped_val));
    Line::from(vec![
        rail.clone(),
        Span::styled(prefix, theme.error),
        Span::styled(clipped_val.clone(), theme.normal),
        Span::raw(" ".repeat(pad)),
    ])
    .render(row_rect, buf);
    let cx = row_rect
        .x
        .saturating_add(2)
        .saturating_add(u16::try_from(display_width(prefix)).unwrap_or(0))
        .saturating_add(u16::try_from(display_width(&clipped_val)).unwrap_or(0));
    (cx, row_rect.y)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal vertical options renderer"
)]
fn render_approval_options_vertical(
    selected: usize,
    read_only: bool,
    session_enabled: bool,
    session_scope: Option<&str>,
    rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) -> [Rect; 4] {
    let session_desc = if !session_enabled {
        "Unavailable for compound/network shell".to_owned()
    } else if let Some(scope) = session_scope {
        format!(
            "Approve \"{}\" in this session",
            truncate_str_to_width(scope, 28)
        )
    } else {
        "Approve this tool for the rest of the session".to_owned()
    };
    let auto_desc = if read_only {
        "Locked by --sandbox read-only"
    } else {
        "Approve & auto-allow workspace file edits"
    };
    let rows_data: [(&str, &str, &str, bool); 4] = [
        ("[y]", "Allow once", "Run this tool call once", true),
        ("[s]", "Allow for session", &session_desc, session_enabled),
        ("[e]", "Auto-Edit mode", auto_desc, !read_only),
        ("[n]", "Deny", "Reject call (press r to add reason)", true),
    ];

    let mut rects = [Rect::ZERO; 4];
    for (idx, (keycap, label, desc, enabled)) in rows_data.iter().enumerate() {
        let y = rect.y.saturating_add(u16::try_from(idx).unwrap_or(0));
        let row_r = Rect::new(rect.x, y, rect.width, 1);
        rects[idx] = row_r;

        let is_sel = idx == selected;
        let marker = if is_sel { "▸ " } else { "  " };
        let key_style = if !enabled {
            theme.dim
        } else if is_sel {
            theme.selection
        } else {
            theme.key_hint
        };
        let label_style = if !enabled {
            theme.dim
        } else if is_sel {
            theme.selection
        } else {
            theme.normal
        };
        let desc_style = if is_sel && *enabled {
            theme.selection
        } else {
            theme.dim
        };

        let left_text = format!("{marker}{keycap} {label}");
        let left_col_w = 24usize.min(inner_w / 2).max(display_width(&left_text));
        let pad_mid = left_col_w
            .saturating_sub(display_width(&left_text))
            .saturating_add(2);
        let desc_budget = inner_w
            .saturating_sub(display_width(&left_text))
            .saturating_sub(pad_mid);
        let clipped_desc = truncate_str_to_width(desc, desc_budget);
        let used = display_width(&left_text)
            .saturating_add(pad_mid)
            .saturating_add(display_width(&clipped_desc));
        let pad_end = inner_w.saturating_sub(used);

        let mut spans = vec![
            rail.clone(),
            Span::styled(marker, label_style),
            Span::styled((*keycap).to_owned(), key_style),
            Span::styled(format!(" {label}"), label_style),
            Span::styled(" ".repeat(pad_mid), label_style),
        ];
        if desc_budget > 0 {
            spans.push(Span::styled(clipped_desc, desc_style));
        }
        if pad_end > 0 {
            spans.push(Span::styled(" ".repeat(pad_end), label_style));
        }
        truncate_line_to_width(&Line::from(spans), rect.width).render(row_r, buf);
    }
    rects
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal horizontal options renderer"
)]
fn render_approval_options_row(
    selected: usize,
    read_only: bool,
    session_enabled: bool,
    session_scope: Option<&str>,
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) -> [Rect; 4] {
    let scoped_session_label = session_scope.map(|scope| {
        let short = truncate_str_to_width(scope, 22);
        format!("[s] Session ({short})")
    });
    let full_session_label = scoped_session_label.as_deref().unwrap_or("[s] Session");
    let full_options = [
        ("[y] Once", true),
        (full_session_label, session_enabled),
        ("[e] Auto-Edit", !read_only),
        ("[n] Deny  [r] Reason", true),
    ];
    let compact_options = [
        ("[y]Once", true),
        ("[s]Sess", session_enabled),
        ("[e]Auto", !read_only),
        ("[n]/[r]", true),
    ];
    let mini_options = [
        ("[y]", true),
        ("[s]", session_enabled),
        ("[e]", !read_only),
        ("[n]/[r]", true),
    ];
    let options_width = |opts: &[(&str, bool); 4], sep_w: usize| -> usize {
        opts.iter().map(|(l, _)| display_width(l)).sum::<usize>() + sep_w * 3
    };
    let (options, sep) = if options_width(&full_options, 2) <= inner_w {
        (full_options, "  ")
    } else if options_width(&compact_options, 1) <= inner_w {
        (compact_options, " ")
    } else {
        (mini_options, " ")
    };

    let mut rects = [Rect::ZERO; 4];
    let max_x = row_rect.x.saturating_add(row_rect.width);
    let mut cursor_x = row_rect.x.saturating_add(2);
    let sep_w = u16::try_from(display_width(sep)).unwrap_or(1);
    let mut inner_spans = Vec::new();
    for (idx, (label, enabled)) in options.iter().enumerate() {
        if idx > 0 {
            inner_spans.push(Span::raw(sep));
            cursor_x = cursor_x.saturating_add(sep_w);
        }
        let w = u16::try_from(display_width(label)).unwrap_or(0);
        if cursor_x < max_x {
            let clipped_w = w.min(max_x.saturating_sub(cursor_x));
            rects[idx] = Rect::new(cursor_x, row_rect.y, clipped_w, 1);
        }
        cursor_x = cursor_x.saturating_add(w);
        let style = if !enabled {
            theme.dim
        } else if idx == selected {
            theme.selection
        } else {
            theme.normal
        };
        inner_spans.push(Span::styled((*label).to_owned(), style));
    }
    let inner_line = truncate_line_to_width(
        &Line::from(inner_spans),
        u16::try_from(inner_w).unwrap_or(u16::MAX),
    );
    let mut opt_spans = vec![rail.clone()];
    opt_spans.extend(inner_line.spans);
    Line::from(opt_spans).render(row_rect, buf);
    rects
}

fn render_approval_footer_row(
    row_rect: Rect,
    editing_reason: bool,
    preview_total: usize,
    preview_start: usize,
    preview_end: usize,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let has_more = preview_total > 0 && (preview_start > 0 || preview_end < preview_total);
    let range_str;
    let mut hints: Vec<(&str, &str)> = Vec::new();
    if has_more {
        range_str = format!("{}-{}/{preview_total}", preview_start + 1, preview_end);
        hints.push(("PgUp/PgDn", range_str.as_str()));
    }
    if editing_reason {
        hints.extend([("Enter", "deny"), ("Esc", "back")]);
    } else {
        hints.extend([("↑/↓", "move"), ("Enter", "confirm"), ("r", "reason")]);
    }
    let spans = render_key_hint_spans(&hints, theme, usize::from(row_rect.width));
    Line::from(spans).render(row_rect, buf);
}

fn is_untrusted_terminal_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

pub(crate) fn escape_untrusted_text(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    for ch in line.chars() {
        if is_untrusted_terminal_char(ch) {
            text.extend(ch.escape_debug());
        } else {
            text.push(ch);
        }
    }
    text
}

fn build_approval_preview_lines(
    req: &PendingApproval,
    width: u16,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let cols = width.saturating_sub(4).max(1);
    if req.tool_name == "edit_file"
        && let (Some(path), Some(old), Some(new)) = (
            req.input.get("path").and_then(Value::as_str),
            req.input.get("old_text").and_then(Value::as_str),
            req.input.get("new_text").and_then(Value::as_str),
        )
    {
        let mut out = Vec::new();
        for mut line in build_edit_preview_diff(path, old, new, None, theme) {
            for span in &mut line.spans {
                if span.content.chars().any(is_untrusted_terminal_char) {
                    span.content = escape_untrusted_text(span.content.as_ref()).into();
                }
            }
            out.extend(wrap_line(&line, cols, None, None));
        }
        return out;
    }

    if req.tool_name == "multi_edit"
        && let Some(preview) = build_multi_edit_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    if req.tool_name == "write_file"
        && let Some(preview) = build_write_file_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    if matches!(req.tool_name.as_str(), "shell_exec" | "shell_bg_start")
        && let Some(preview) = build_shell_preview_lines(req, cols, theme)
    {
        return preview;
    }

    if req.tool_name == "spawn_subagent"
        && let Some(preview) = build_subagent_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    let (pretty, truncated_bytes) =
        format_bounded_json_preview(&req.input, MAX_APPROVAL_JSON_PREVIEW_BYTES);
    let mut out = Vec::new();
    let mut hit_line_cap = false;
    for line in pretty.lines() {
        let safe = escape_untrusted_text(line);
        let wrapped = wrap_line(
            &Line::from(Span::styled(format!("  {safe}"), theme.normal)),
            cols,
            None,
            None,
        );
        if out.len().saturating_add(wrapped.len()) > MAX_APPROVAL_JSON_PREVIEW_LINES {
            let room = MAX_APPROVAL_JSON_PREVIEW_LINES.saturating_sub(out.len());
            out.extend(wrapped.into_iter().take(room));
            hit_line_cap = true;
            break;
        }
        out.extend(wrapped);
    }
    if truncated_bytes || hit_line_cap {
        let note = if truncated_bytes {
            "  … (JSON preview truncated at 16 KiB)"
        } else {
            "  … (JSON preview truncated at 200 lines)"
        };
        out.push(Line::from(Span::styled(note, theme.dim)));
    }
    out
}

const MAX_APPROVAL_JSON_PREVIEW_BYTES: usize = 16 * 1024;
const MAX_APPROVAL_JSON_PREVIEW_LINES: usize = 200;

struct BoundedPreviewWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl std::io::Write for BoundedPreviewWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len() >= self.limit {
            self.truncated = true;
            return Err(std::io::Error::other("preview byte cap reached"));
        }
        let room = self.limit.saturating_sub(self.buf.len());
        if data.len() <= room {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        } else {
            self.buf.extend_from_slice(&data[..room]);
            self.truncated = true;
            Err(std::io::Error::other("preview byte cap reached"))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn format_bounded_json_preview(value: &Value, max_bytes: usize) -> (String, bool) {
    let mut writer = BoundedPreviewWriter {
        buf: Vec::with_capacity(max_bytes.min(4096)),
        limit: max_bytes,
        truncated: false,
    };
    let _ = serde_json::to_writer_pretty(&mut writer, value);
    let mut valid_len = writer.buf.len();
    while valid_len > 0 && std::str::from_utf8(&writer.buf[..valid_len]).is_err() {
        valid_len -= 1;
    }
    writer.buf.truncate(valid_len);
    let text = String::from_utf8(writer.buf).unwrap_or_default();
    (text, writer.truncated)
}

fn build_shell_preview_lines(
    req: &PendingApproval,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let cmd = req.input.get("command").and_then(Value::as_str)?;
    let network = req
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bg_tag = if req.tool_name == "shell_bg_start" {
        " (background)"
    } else {
        ""
    };
    let mut out = wrap_line(
        &Line::styled(format!("allow_network: {network}{bg_tag}"), theme.warn),
        cols,
        None,
        None,
    );
    if let Some(cwd) = req.input.get("cwd").and_then(Value::as_str) {
        let safe_cwd = escape_untrusted_text(&format!("{cwd:?}"));
        out.extend(wrap_line(
            &Line::styled(format!("cwd: {safe_cwd}"), theme.dim),
            cols,
            None,
            None,
        ));
    }
    for (idx, line) in cmd.split('\n').enumerate() {
        let prefix = if idx == 0 { "$ " } else { "| " };
        let text = format!("{prefix}{}", escape_untrusted_text(line));
        out.extend(wrap_line(
            &Line::styled(text, theme.shell_accent),
            cols,
            None,
            None,
        ));
    }
    Some(out)
}

fn build_subagent_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let prompt = input.get("prompt").and_then(Value::as_str)?;
    let read_only = input
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let model = input
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("inherit");
    let effort = input
        .get("effort")
        .and_then(Value::as_str)
        .unwrap_or("inherit");
    let mode_label = if read_only {
        "read-only (parallel)"
    } else {
        "standard (serial)"
    };
    let safe_model = escape_untrusted_text(model);
    let safe_effort = escape_untrusted_text(effort);
    let mut out = wrap_line(
        &Line::styled(
            format!("mode: {mode_label} · model: {safe_model} · effort: {safe_effort}"),
            theme.info,
        ),
        cols,
        None,
        None,
    );
    for line in prompt.lines().take(20) {
        out.extend(wrap_line(
            &Line::styled(escape_untrusted_text(line), theme.normal),
            cols,
            None,
            None,
        ));
    }
    Some(out)
}

fn build_multi_edit_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let path = input.get("path").and_then(Value::as_str)?;
    let edits = input.get("edits").and_then(Value::as_array)?;
    let mut out = Vec::new();
    for (idx, edit) in edits.iter().enumerate() {
        let (Some(old), Some(new)) = (
            edit.get("old_text").and_then(Value::as_str),
            edit.get("new_text").and_then(Value::as_str),
        ) else {
            continue;
        };
        let label = format!("{path} [edit #{}/{}]", idx + 1, edits.len());
        for mut line in build_edit_preview_diff(&label, old, new, None, theme) {
            for span in &mut line.spans {
                if span.content.chars().any(is_untrusted_terminal_char) {
                    span.content = escape_untrusted_text(span.content.as_ref()).into();
                }
            }
            out.extend(wrap_line(&line, cols, None, None));
        }
    }
    (!out.is_empty()).then_some(out)
}

fn build_write_file_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let path = input.get("path").and_then(Value::as_str)?;
    let content = input.get("content").and_then(Value::as_str)?;
    let total_lines = content.lines().count();
    let mut out = wrap_line(
        &Line::styled(
            format!(
                "+++ {} ({} bytes, {} lines)",
                escape_untrusted_text(path),
                content.len(),
                total_lines
            ),
            theme.diff_header,
        ),
        cols,
        None,
        None,
    );
    for (idx, raw) in content.lines().take(80).enumerate() {
        let safe = escape_untrusted_text(raw);
        let line = Line::styled(format!("  +{:>3} | {safe}", idx + 1), theme.diff_add);
        out.extend(wrap_line(&line, cols, None, None));
    }
    if total_lines > 80 {
        out.push(Line::styled(
            format!("  … +{} more line(s)", total_lines - 80),
            theme.dim,
        ));
    }
    Some(out)
}

/// 通用模糊搜索选择器状态（驱动 Model Picker / Session Picker / Rewind Picker）。
#[derive(Debug, Clone)]
pub struct PickerState<T> {
    /// 面板标题。
    pub title: String,
    /// 实时过滤输入框文本。
    pub filter: String,
    /// 过滤框光标字节偏移。
    pub(crate) filter_cursor: usize,
    /// 原始候选项。
    pub items: Vec<T>,
    /// 过滤后的 `(原索引, 命中位置)` 列表。
    pub filtered: Vec<(usize, Vec<usize>)>,
    /// 当前高亮序号（在 `filtered` 中）。
    pub selected: usize,
    /// 滚动偏移。
    pub scroll: usize,
    /// 可选过滤开关（例如 Session Picker 的“全部工作区”切换）。
    pub show_all: bool,
}

impl<T> PickerState<T> {
    /// 构造选择器状态。
    pub fn new(title: impl Into<String>, items: Vec<T>, show_all: bool) -> Self {
        let filtered = (0..items.len()).map(|i| (i, Vec::new())).collect();
        Self {
            title: title.into(),
            filter: String::new(),
            filter_cursor: 0,
            items,
            filtered,
            selected: 0,
            scroll: 0,
            show_all,
        }
    }

    /// 向上移动光标。
    pub fn select_prev(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        if self.selected == 0 {
            self.selected = self.filtered.len() - 1;
        } else {
            self.selected -= 1;
        }
        self.sync_scroll();
    }

    /// 向下移动光标。
    pub fn select_next(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.filtered.len();
        self.sync_scroll();
    }

    /// 返回当前选中原始项。
    pub fn selected_item(&self) -> Option<&T> {
        self.filtered
            .get(self.selected)
            .and_then(|(idx, _)| self.items.get(*idx))
    }

    fn sync_scroll(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + MAX_POPUP_ROWS {
            self.scroll = self.selected + 1 - MAX_POPUP_ROWS;
        }
    }

    /// 使用给定字符串提取器重算模糊过滤排序。
    pub fn refilter(&mut self, mut key_fn: impl FnMut(&T) -> Option<String>) {
        let needle = self.filter.trim();
        let mut scored: Vec<(i32, usize, Vec<usize>)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| {
                let text = key_fn(item)?;
                let (score, idxs) = fuzzy_score(&text, needle)?;
                Some((score, idx, idxs))
            })
            .collect();
        if !needle.is_empty() {
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        }
        self.filtered = scored
            .into_iter()
            .map(|(_, idx, idxs)| (idx, idxs))
            .collect();
        self.selected = 0;
        self.scroll = 0;
    }
}

/// 模型交互选择器状态（支持过滤、仅显示已配置密钥模型、`Ctrl+K` 配置密钥与 `F5` 同步目录）。
#[derive(Debug, Clone)]
pub struct ModelPickerState {
    /// 通用模糊选择器内部状态。
    pub picker: PickerState<ModelOption>,
    /// 是否仅展示已具备可用凭据的模型（`Tab` 切换）。
    pub ready_only: bool,
    /// 保存网关后仅展示本次探测返回的模型，保留同名模型的提供商身份。
    pub discovered: Option<(String, std::collections::BTreeSet<String>)>,
}

impl ModelPickerState {
    /// 构造模型选择器状态（默认仅展示已完成登录或已配置可用凭据的模型）。
    pub fn new(models: Vec<ModelOption>) -> Self {
        let mut st = Self {
            picker: PickerState::new("Switch Model", models, false),
            ready_only: true,
            discovered: None,
        };
        st.refilter();
        st
    }

    /// 是否存在任意已完成登录或可用凭据配置的模型。
    pub fn has_any_ready(&self) -> bool {
        self.picker.items.iter().any(|m| m.auth_ready)
    }

    /// 高亮当前正在使用的 `(provider_id, model_id)`。
    pub fn select_active(&mut self, provider_id: &str, model_id: &str) {
        if let Some(pos) = self.picker.filtered.iter().position(|(index, _)| {
            let m = &self.picker.items[*index];
            m.provider_id == provider_id && m.model_id == model_id
        }) {
            self.picker.selected = pos;
            self.picker.sync_scroll();
        }
    }

    /// 后台刷新元数据时保留选中项，避免用户按 Enter 时切到另一模型。
    pub(crate) fn refresh_models(&mut self, models: Vec<ModelOption>) {
        let current = self.picker.selected_item().cloned();
        self.picker.items = models;
        self.refilter();
        if let Some(selected) = current
            && let Some(pos) = self.picker.filtered.iter().position(|(index, _)| {
                let m = &self.picker.items[*index];
                m.provider_id == selected.provider_id && m.model_id == selected.model_id
            })
        {
            self.picker.selected = pos;
            self.picker.sync_scroll();
        }
    }

    /// 根据过滤词与 `ready_only` 开关重新过滤候选模型。
    pub fn refilter(&mut self) {
        let ready_only = self.ready_only;
        self.picker.refilter(|m| {
            if let Some((provider, ids)) = &self.discovered
                && (m.provider_id != *provider || !ids.contains(&m.model_id))
            {
                return None;
            }
            if ready_only && !m.auth_ready {
                return None;
            }
            Some(format!("{} {}", m.provider_id, m.model_id))
        });
    }
}

/// 会话恢复与管理选择器状态（支持工作区范围切换、内联重命名、导出与二次确认删除）。
#[derive(Debug, Clone)]
pub struct SessionPickerState {
    /// 通用模糊选择器内部状态。
    pub picker: PickerState<SessionOption>,
    /// 当前会话绑定的工作区根目录。
    pub workspace_path: String,
    /// 内联重命名草稿 `(session_id, draft_title)`。
    pub renaming: Option<(SessionId, String)>,
    /// 内联重命名光标字节偏移。
    pub(crate) renaming_cursor: usize,
    /// 等待删除二次确认的目标会话 ID。
    pub confirm_delete: Option<SessionId>,
    /// 底部提示消息。
    pub status_msg: Option<(String, bool)>,
}

impl SessionPickerState {
    /// 构造会话选择器并默认过滤当前工作区会话。
    pub fn new(sessions: Vec<SessionOption>, workspace_path: String) -> Self {
        let mut st = Self {
            picker: PickerState::new("Resume & Manage Sessions", sessions, false),
            workspace_path,
            renaming: None,
            renaming_cursor: 0,
            confirm_delete: None,
            status_msg: None,
        };
        st.refilter();
        st
    }

    /// 按过滤词与工作区作用域开关重新过滤会话列表。
    pub fn refilter(&mut self) {
        let show_all = self.picker.show_all;
        let ws = self.workspace_path.as_str();
        self.picker.refilter(|s| {
            if !show_all && s.workspace_root.as_deref().is_some_and(|w| w != ws) {
                None
            } else {
                Some(format!(
                    "{} {} {}",
                    s.id,
                    s.model,
                    s.title.as_deref().unwrap_or("")
                ))
            }
        });
    }
}

/// `/mode` 或 `/effort` 无参触发的轻量快速单选浮窗（支持 Turn 运行中直达展示）。
#[derive(Debug, Clone)]
pub struct QuickSelectItem {
    /// 提交给斜杠命令的参数值。
    pub value: String,
    /// 显示名。
    pub label: String,
    /// 右侧说明。
    pub description: String,
    /// 当前是否处于激活态。
    pub is_active: bool,
    /// 是否被当前安全策略锁定。
    pub locked: bool,
}

/// 通用单选快速面板状态。
#[derive(Debug, Clone)]
pub struct QuickSelectOverlayState {
    /// 面板标题。
    pub title: String,
    /// 选中后派发的命令名（如 `"mode"` / `"effort"`）。
    pub command_name: String,
    /// 候选项列表。
    pub items: Vec<QuickSelectItem>,
    /// 当前高亮下标。
    pub selected: usize,
    /// 列表滚动偏移。
    pub scroll: usize,
}

impl QuickSelectOverlayState {
    /// 创建快速选择器，默认高亮当前激活项。
    pub fn new(
        title: impl Into<String>,
        command_name: impl Into<String>,
        items: Vec<QuickSelectItem>,
    ) -> Self {
        let selected = items.iter().position(|it| it.is_active).unwrap_or(0);
        Self {
            title: title.into(),
            command_name: command_name.into(),
            items,
            selected,
            scroll: 0,
        }
    }

    /// 处理鼠标滚轮上下滚动选中项。
    pub fn handle_mouse_scroll(&mut self, up: bool) -> bool {
        if self.items.is_empty() {
            return false;
        }
        if up {
            self.selected = self.selected.checked_sub(1).unwrap_or(self.items.len() - 1);
        } else {
            self.selected = (self.selected + 1) % self.items.len();
        }
        true
    }

    /// 渲染快速选择器浮窗。
    pub fn render(&self, area: Rect, buf: &mut Buffer, theme: &ThemePalette) -> Option<(u16, u16)> {
        if area.width < 18 || area.height < 4 {
            return None;
        }
        render_box_top(
            area,
            buf,
            &format!(" {} ", self.title),
            None,
            theme.border_focus,
            theme.brand,
        );
        let inner_w = usize::from(area.width).saturating_sub(4);
        let visible = usize::from(area.height.saturating_sub(2));
        let mut eff_scroll = self.scroll;
        if visible > 0 {
            if self.selected < eff_scroll {
                eff_scroll = self.selected;
            } else if self.selected >= eff_scroll + visible {
                eff_scroll = self.selected + 1 - visible;
            }
        }
        for row in 0..visible {
            let idx = eff_scroll + row;
            let y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(row).unwrap_or(0));
            let Some(item) = self.items.get(idx) else {
                Line::from(vec![
                    Span::styled("  ", theme.border_focus),
                    Span::raw(" ".repeat(inner_w)),
                    Span::styled("  ", theme.border_focus),
                ])
                .render(Rect::new(area.x, y, area.width, 1), buf);
                continue;
            };
            let is_sel = idx == self.selected;
            let row_rect = Rect::new(area.x, y, area.width, 1);
            if self.command_name == "effort" {
                render_effort_quick_select_row(item, is_sel, inner_w, row_rect, buf, theme);
                continue;
            }
            let row_st = if is_sel {
                theme.selection
            } else {
                theme.normal
            };
            let mark = if item.is_active { "● " } else { "  " };
            let left =
                truncate_str_to_width(&format!("{mark}{}", item.label), (inner_w / 2).max(12));
            let left_w = display_width(&left);
            let desc = truncate_str_to_width(&item.description, inner_w.saturating_sub(left_w + 2));
            let pad = inner_w
                .saturating_sub(left_w)
                .saturating_sub(display_width(&desc));
            let desc_st = if is_sel {
                theme.selection
            } else if item.locked {
                theme.warn
            } else {
                theme.dim
            };
            Line::from(vec![
                Span::styled("  ", theme.border_focus),
                Span::styled(left, row_st),
                Span::styled(" ".repeat(pad), row_st),
                Span::styled(desc, desc_st),
                Span::styled("  ", theme.border_focus),
            ])
            .render(row_rect, buf);
        }
        render_box_bottom_hints(
            area,
            buf,
            &[("↑/↓", "move"), ("Enter", "apply"), ("Esc", "close")],
            theme.border_focus,
            theme,
        );
        None
    }
}

fn render_effort_quick_select_row(
    item: &QuickSelectItem,
    is_sel: bool,
    inner_w: usize,
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let level = crate::status_bar::effort_level_from_str(&item.value);
    let (_icon, meter_style, label_style) = theme.effort_badge(level);
    let row_st = if is_sel {
        theme.selection
    } else {
        theme.normal
    };
    let mark = if item.is_active { "✓ " } else { "  " };
    let mark_st = if item.is_active && !is_sel {
        theme.success
    } else {
        row_st
    };
    let m_st = if is_sel { theme.selection } else { meter_style };
    let track_st = if is_sel {
        theme.selection
    } else {
        theme.gauge_track
    };
    let lbl_st = if is_sel { theme.selection } else { label_style };

    let mut left_spans = vec![Span::styled(mark, mark_st)];
    if level > 0 {
        left_spans.push(Span::styled("●".repeat(level), m_st));
    }
    if level < 5 {
        left_spans.push(Span::styled("○".repeat(5 - level), track_st));
    }
    left_spans.push(Span::styled(format!(" {}", item.label), lbl_st));

    let left_budget = (inner_w / 2).max(12);
    let left_line = truncate_line_to_width(
        &Line::from(left_spans),
        u16::try_from(left_budget).unwrap_or(u16::MAX),
    );
    let left_w: usize = left_line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let desc = truncate_str_to_width(&item.description, inner_w.saturating_sub(left_w + 2));
    let pad = inner_w
        .saturating_sub(left_w)
        .saturating_sub(display_width(&desc));
    let desc_st = if is_sel {
        theme.selection
    } else if item.locked {
        theme.warn
    } else {
        theme.dim
    };

    let mut spans = vec![Span::styled("  ", theme.border_focus)];
    spans.extend(left_line.spans);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), row_st));
    }
    spans.push(Span::styled(desc, desc_st));
    spans.push(Span::styled("  ", theme.border_focus));
    Line::from(spans).render(row_rect, buf);
}

/// 当前正在底部占位的交互式模态覆盖层。
#[derive(Debug, Clone)]
pub enum ActiveOverlay {
    /// 工具人工审批面板（含排队与拒绝理由输入）。
    Approval(ApprovalOverlayState),
    /// `ask_user` 交互式澄清提问面板（支持单选、多选与自由文本）。
    UserQuestion(UserQuestionOverlayState),
    /// 模型交互模糊选择器（`Ctrl+P` / `/model`）。
    ModelPicker(ModelPickerState),
    /// 会话恢复与管理选择器（`/resume`）。
    SessionPicker(SessionPickerState),
    /// 非破坏式 DAG 回退选择器（`Esc Esc` / `/rewind`）。
    RewindPicker(PickerState<RewindPoint>),
    /// API Key 与自定义网关交互配置浮窗（`/login`）。
    Auth(AuthOverlayState),
    /// 交互式配置编辑器浮窗（`/settings`）。
    Settings(SettingsOverlayState),
    /// 底部状态栏图形自定义浮窗（`/statusbar`）。
    StatusBar(Box<StatusBarOverlayState>),
    /// `/mode` 或 `/effort` 快速直选面板。
    QuickSelect(QuickSelectOverlayState),
    /// 环境健康诊断与一键修复浮窗（`/doctor`）。
    Doctor(DoctorOverlayState),
    /// 快捷键与斜杠命令速查卡（`/help`）。
    Help {
        /// 当前滚动行偏移。
        scroll: usize,
    },
}

impl ActiveOverlay {
    /// 返回覆盖层所需渲染高度。
    pub fn desired_height(&self, width: u16, max_height: u16, theme: &ThemePalette) -> u16 {
        match self {
            Self::Approval(app) => app.desired_height(width, max_height, theme),
            Self::UserQuestion(q) => q.desired_height(width, max_height),
            Self::ModelPicker(m) => picker_height(m.picker.filtered.len(), max_height),
            Self::SessionPicker(s) => picker_height(s.picker.filtered.len(), max_height),
            Self::RewindPicker(p) => picker_height(p.filtered.len(), max_height),
            Self::Auth(a) => a.desired_height(max_height),
            Self::Settings(s) => s.desired_height(max_height),
            Self::StatusBar(sb) => sb.desired_height(max_height),
            Self::QuickSelect(q) => {
                let rows = u16::try_from(q.items.len().clamp(1, MAX_POPUP_ROWS)).unwrap_or(6);
                rows.saturating_add(2).min(max_height.max(4))
            }
            Self::Doctor(d) => d.desired_height(max_height),
            Self::Help { .. } => max_height.clamp(8, 18),
        }
    }
}

fn picker_height(row_count: usize, max_height: u16) -> u16 {
    let rows = u16::try_from(row_count.clamp(1, MAX_POPUP_ROWS)).unwrap_or(8);
    // 顶部边框 + 过滤栏 + 行列表 + 底部提示边框
    rows.saturating_add(3).min(max_height.max(4))
}

/// 渲染通用模糊选择器浮窗并给出滤框硬件光标坐标。
pub fn render_picker_box<T>(
    picker: &PickerState<T>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    format_row: impl FnMut(&T) -> (String, String, bool),
    footer_hint: &str,
) -> Option<(u16, u16)> {
    render_picker_box_with_empty(
        picker,
        area,
        buf,
        theme,
        format_row,
        footer_hint,
        "(no matching items)",
    )
}

/// 同 [`render_picker_box`]，允许自定义空状态引导文本。
pub fn render_picker_box_with_empty<T>(
    picker: &PickerState<T>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    mut format_row: impl FnMut(&T) -> (String, String, bool),
    footer_hint: &str,
    empty_message: &str,
) -> Option<(u16, u16)> {
    if area.width < 16 || area.height < 4 {
        return None;
    }
    let box_w = usize::from(area.width);
    let inner_w = box_w.saturating_sub(4);
    let cursor = render_picker_chrome(picker, area, buf, theme, box_w, inner_w, footer_hint);

    let visible_rows = usize::from(area.height.saturating_sub(3));
    let mut effective_scroll = picker.scroll;
    if visible_rows > 0 {
        if picker.selected < effective_scroll {
            effective_scroll = picker.selected;
        } else if picker.selected >= effective_scroll + visible_rows {
            effective_scroll = picker.selected + 1 - visible_rows;
        }
    }

    if picker.filtered.is_empty() {
        let msg = truncate_str_to_width(empty_message, inner_w);
        let pad = inner_w.saturating_sub(display_width(&msg));
        Line::from(vec![
            Span::styled("  ", theme.border_focus),
            Span::styled(msg, theme.dim),
            Span::raw(" ".repeat(pad)),
            Span::styled("  ", theme.border_focus),
        ])
        .render(
            Rect::new(area.x, area.y.saturating_add(2), area.width, 1),
            buf,
        );
    }

    let needle = picker.filter.trim();
    for row in 0..visible_rows {
        let y = area
            .y
            .saturating_add(2)
            .saturating_add(u16::try_from(row).unwrap_or(0));
        let Some((orig_idx, _)) = picker.filtered.get(effective_scroll + row) else {
            if !(picker.filtered.is_empty() && row == 0) {
                Line::from(vec![
                    Span::styled("  ", theme.border_focus),
                    Span::raw(" ".repeat(inner_w)),
                    Span::styled("  ", theme.border_focus),
                ])
                .render(Rect::new(area.x, y, area.width, 1), buf);
            }
            continue;
        };
        let (left_label, right_meta, is_active) = format_row(&picker.items[*orig_idx]);
        let label_idxs = if needle.is_empty() {
            Vec::new()
        } else {
            fuzzy_score(&left_label, needle).map_or_else(Vec::new, |(_, pos)| pos)
        };
        render_picker_item_row(
            Rect::new(area.x, y, area.width, 1),
            buf,
            theme,
            inner_w,
            effective_scroll + row == picker.selected,
            &left_label,
            &right_meta,
            is_active,
            &label_idxs,
        );
    }

    Some(cursor)
}

fn render_picker_chrome<T>(
    picker: &PickerState<T>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    box_w: usize,
    inner_w: usize,
    footer_hint: &str,
) -> (u16, u16) {
    let title = truncate_str_to_width(
        &format!(" {} ({}) ", picker.title, picker.filtered.len()),
        box_w.saturating_sub(2),
    );
    let fill = box_w
        .saturating_sub(2)
        .saturating_sub(display_width(&title));
    Line::from(vec![
        Span::styled(" ", theme.border_focus),
        Span::styled(title, theme.brand),
        Span::styled(" ".repeat(fill), theme.border_focus),
        Span::styled(" ", theme.border_focus),
    ])
    .render(Rect::new(area.x, area.y, area.width, 1), buf);

    let filter_y = area.y.saturating_add(1);
    let filter_prefix = "Filter: ";
    let filter_text =
        truncate_str_to_width(&picker.filter, inner_w.saturating_sub(filter_prefix.len()));
    let f_pad = inner_w
        .saturating_sub(filter_prefix.len())
        .saturating_sub(display_width(&filter_text));
    Line::from(vec![
        Span::styled("  ", theme.border_focus),
        Span::styled(filter_prefix, theme.dim),
        Span::styled(filter_text.clone(), theme.normal),
        Span::raw(" ".repeat(f_pad)),
        Span::styled("  ", theme.border_focus),
    ])
    .render(Rect::new(area.x, filter_y, area.width, 1), buf);

    let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));
    let clipped_hint = truncate_str_to_width(footer_hint, box_w.saturating_sub(4));
    let b_fill = box_w
        .saturating_sub(2)
        .saturating_sub(display_width(&clipped_hint));
    Line::from(vec![
        Span::styled(" ", theme.border_focus),
        Span::styled(clipped_hint, theme.dim),
        Span::styled(" ".repeat(b_fill), theme.border_focus),
        Span::styled(" ", theme.border_focus),
    ])
    .render(Rect::new(area.x, bottom_y, area.width, 1), buf);

    let cursor_col = SingleLineInput::cursor_col(&picker.filter, picker.filter_cursor)
        .min(display_width(&filter_text));
    let cx = area
        .x
        .saturating_add(2 + u16::try_from(filter_prefix.len()).unwrap_or(0))
        .saturating_add(u16::try_from(cursor_col).unwrap_or(0));
    (cx, filter_y)
}

#[expect(clippy::too_many_arguments, reason = "internal picker row helper")]
fn render_picker_item_row(
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    inner_w: usize,
    is_sel: bool,
    left_label: &str,
    right_meta: &str,
    is_active: bool,
    idxs: &[usize],
) {
    let marker = if is_active { "✓ " } else { "  " };
    let base_style = if is_sel {
        theme.selection
    } else {
        theme.normal
    };
    let hl_style = if is_sel {
        theme.selection
    } else {
        theme.match_highlight
    };
    let meta_style = if is_sel { theme.selection } else { theme.dim };

    let left_budget = (inner_w / 2).max(16).min(inner_w);
    let mut spans = vec![
        Span::styled("  ", theme.border_focus),
        Span::styled(
            marker,
            if is_active && !is_sel {
                theme.success
            } else {
                base_style
            },
        ),
    ];
    let mut left_spans = highlight_matched_str(
        left_label,
        idxs,
        base_style,
        hl_style,
        left_budget.saturating_sub(2),
    );
    let left_w: usize = 2 + left_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum::<usize>();
    spans.append(&mut left_spans);

    let right_budget = inner_w.saturating_sub(left_w).saturating_sub(2);
    if right_budget > 4 && !right_meta.is_empty() {
        spans.push(Span::styled("  ", base_style));
        let meta = truncate_str_to_width(right_meta, right_budget);
        let used = left_w + 2 + display_width(&meta);
        spans.push(Span::styled(meta, meta_style));
        let pad = inner_w.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base_style));
        }
    } else {
        let pad = inner_w.saturating_sub(left_w);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base_style));
        }
    }
    spans.push(Span::styled("  ", theme.border_focus));
    Line::from(spans).render(row_rect, buf);
}

/// 渲染分类快捷键与常用命令速查覆盖层。
pub fn render_help_overlay(
    scroll: usize,
    commands: &[SlashCommandItem],
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    if area.width < 16 || area.height < 5 {
        return;
    }
    let box_w = usize::from(area.width);
    let inner_w = box_w.saturating_sub(4);

    let mut rows = vec![
        "Enter submit / steer  |  Alt+Enter queue / newline  |  Shift+Enter newline".to_owned(),
        "Shift+Tab mode  |  Ctrl+P models  |  Ctrl+T thinking  |  Alt+E/Click expand  |  Ctrl+Shift+C/Alt+C/Drag copy"
            .to_owned(),
        "Esc cancel/close  |  Esc Esc rewind  |  /login keys  |  /settings prefs  |  /doctor fix"
            .to_owned(),
        String::new(),
    ];
    for cmd in commands {
        let hint = cmd
            .arg_hint
            .as_deref()
            .map_or_else(String::new, |h| format!(" {h}"));
        rows.push(format!(
            "/{:<26} {}",
            format!("{}{hint}", cmd.name),
            cmd.summary
        ));
    }

    let visible = usize::from(area.height.saturating_sub(2));
    let max_scroll = rows.len().saturating_sub(visible);
    let start = scroll.min(max_scroll);
    let badge = if rows.len() > visible {
        format!(" {}/{} ", start + 1, rows.len())
    } else {
        format!(" {} cmds ", commands.len())
    };
    render_box_top(
        area,
        buf,
        " Keyboard Shortcuts & Commands ",
        Some((&badge, theme.dim)),
        theme.border_focus,
        theme.brand,
    );

    for row in 0..visible {
        let y = area
            .y
            .saturating_add(1)
            .saturating_add(u16::try_from(row).unwrap_or(0));
        let text = rows.get(start + row).map_or("", String::as_str);
        let clipped = truncate_str_to_width(text, inner_w);
        let pad = inner_w.saturating_sub(display_width(&clipped));
        Line::from(vec![
            Span::styled("  ", theme.border_focus),
            Span::styled(
                clipped,
                if start + row < 3 {
                    theme.info
                } else {
                    theme.normal
                },
            ),
            Span::raw(" ".repeat(pad)),
            Span::styled("  ", theme.border_focus),
        ])
        .render(Rect::new(area.x, y, area.width, 1), buf);
    }

    render_box_bottom_hints(
        area,
        buf,
        &[("↑/↓", "scroll"), ("Esc", "close")],
        theme.border_focus,
        theme,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matcher_ranks_prefix_and_segments_higher_and_tracks_indices() {
        let (s1, idx1) = fuzzy_score("crates/medal-tui/src/state.rs", "state").unwrap();
        let (s2, _) =
            fuzzy_score("crates/medal-store/src/lib.rs", "state").unwrap_or((i32::MIN, vec![]));
        assert!(s1 > s2);
        assert_eq!(idx1.len(), 5);
    }

    #[test]
    fn autocomplete_matches_slash_commands_args_and_at_paths() {
        let cmds = vec![
            SlashCommandItem {
                name: "model".to_owned(),
                aliases: vec!["m".to_owned()],
                category: "Model".to_owned(),
                arg_hint: Some("[model_id]".to_owned()),
                summary: "Switch model".to_owned(),
                completer: SlashCompleterKind::ModelId,
            },
            SlashCommandItem {
                name: "mode".to_owned(),
                aliases: vec![],
                category: "Model".to_owned(),
                arg_hint: Some("[mode]".to_owned()),
                summary: "Switch mode".to_owned(),
                completer: SlashCompleterKind::PolicyMode,
            },
        ];
        let models = vec![ModelOption {
            provider_id: "anthropic".to_owned(),
            model_id: "claude-sonnet-5-6".to_owned(),
            display_name: "Sonnet 5.6".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            input_per_mtok: Some(3.0),
            output_per_mtok: Some(15.0),
            auth_ready: true,
            auth_tag: Some("env".to_owned()),
        }];
        let files = FileIndex {
            files: vec!["src/main.rs".to_owned(), "Cargo.toml".to_owned()],
            ready: true,
        };

        let mut pop = AutocompletePopup::default();
        pop.recompute("/mo", 3, &cmds, &models, &[], &[], &files);
        assert!(pop.visible);
        assert!(pop.items.iter().any(|it| it.replacement == "/model"));

        pop.recompute("/model son", 10, &cmds, &models, &[], &[], &files);
        assert!(pop.visible);
        assert_eq!(pop.items[0].replacement, "claude-sonnet-5-6");

        pop.recompute("read @src/ma", 12, &cmds, &models, &[], &[], &files);
        assert!(pop.visible);
        assert_eq!(pop.items[0].replacement, "@src/main.rs");
    }

    #[test]
    fn highlight_matched_str_respects_max_width_for_trailing_cjk() {
        let theme = ThemePalette::adaptive(true);
        let spans = highlight_matched_str("ab你好", &[0], theme.normal, theme.match_highlight, 3);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "ab…");
        assert!(display_width(&text) <= 3);
    }

    #[test]
    fn picker_box_sizes_exact_rows_scrolls_short_terminals_and_aligns_highlights() {
        let theme = ThemePalette::adaptive(true);
        let models = vec![
            ModelOption {
                provider_id: "anthropic".to_owned(),
                model_id: "alpha-model".to_owned(),
                display_name: "Alpha".to_owned(),
                protocol: WireProtocol::AnthropicMessages,
                context_window: 200_000,
                max_output_tokens: 16_000,
                supports_thinking: true,
                input_per_mtok: None,
                output_per_mtok: None,
                auth_ready: true,
                auth_tag: None,
            },
            ModelOption {
                provider_id: "openai".to_owned(),
                model_id: "beta-model".to_owned(),
                display_name: "Beta".to_owned(),
                protocol: WireProtocol::OpenAiResponses,
                context_window: 200_000,
                max_output_tokens: 16_000,
                supports_thinking: true,
                input_per_mtok: None,
                output_per_mtok: None,
                auth_ready: false,
                auth_tag: None,
            },
            ModelOption {
                provider_id: "deepseek".to_owned(),
                model_id: "gamma-model".to_owned(),
                display_name: "Gamma".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                context_window: 128_000,
                max_output_tokens: 8_000,
                supports_thinking: true,
                input_per_mtok: None,
                output_per_mtok: None,
                auth_ready: true,
                auth_tag: None,
            },
        ];

        let mut picker = PickerState::new("Switch Model", models, false);
        assert_eq!(picker_height(picker.filtered.len(), 20), 6);

        picker.filter = "gamma".to_owned();
        picker.refilter(|m| Some(format!("{} {}", m.provider_id, m.model_id)));
        let area = Rect::new(0, 0, 60, picker_height(picker.filtered.len(), 20));
        let mut buf = Buffer::empty(area);
        render_picker_box(
            &picker,
            area,
            &mut buf,
            &theme,
            |m| (m.model_id.clone(), m.provider_id.clone(), false),
            " hint ",
        );
        // 选中行（row 2）不应因为复合 key 的前缀偏移把 highlight 错标，且紧接着就是快捷键提示（row 3）
        assert_eq!(buf.cell((2, 3)).unwrap().symbol(), "h");

        // 矮终端下即使 selected > visible_rows，选中项仍能滚动进入可见窗口
        let mut full_picker = PickerState::new("Switch Model", picker.items.clone(), false);
        full_picker.select_next();
        full_picker.select_next();
        let short_area = Rect::new(0, 0, 60, 5); // visible_rows = 2
        let mut short_buf = Buffer::empty(short_area);
        render_picker_box(
            &full_picker,
            short_area,
            &mut short_buf,
            &theme,
            |m| (m.model_id.clone(), m.provider_id.clone(), false),
            " hint ",
        );
        let row3: String = (0..60)
            .map(|x| short_buf.cell((x, 3)).unwrap().symbol())
            .collect();
        assert!(
            row3.contains("gamma-model"),
            "missing selected item in {row3:?}"
        );
    }

    #[test]
    fn help_overlay_only_styles_shortcut_header_rows_when_scrolled() {
        let theme = ThemePalette::adaptive(true);
        let cmds: Vec<SlashCommandItem> = (0..6)
            .map(|i| SlashCommandItem {
                name: format!("cmd{i}"),
                aliases: Vec::new(),
                category: "Cat".to_owned(),
                arg_hint: None,
                summary: format!("summary {i}"),
                completer: SlashCompleterKind::None,
            })
            .collect();
        let area = Rect::new(0, 0, 80, 6);
        let mut un_scrolled = Buffer::empty(area);
        render_help_overlay(0, &cmds, area, &mut un_scrolled, &theme);
        assert_eq!(un_scrolled.cell((2, 1)).unwrap().style().fg, theme.info.fg);

        let mut buf = Buffer::empty(area);
        render_help_overlay(4, &cmds, area, &mut buf, &theme);
        assert_ne!(buf.cell((2, 1)).unwrap().style().fg, theme.info.fg);
        assert_eq!(
            buf.cell((2, 1)).unwrap().style().fg,
            Some(ratatui::style::Color::Reset)
        );
    }

    #[test]
    fn autocomplete_matches_aliases_quotes_spaces_and_scrolls_short_terminal() {
        let theme = ThemePalette::adaptive(false);
        let cmds = vec![
            SlashCommandItem {
                name: "rewind".to_owned(),
                aliases: vec!["undo".to_owned()],
                category: "Session".to_owned(),
                arg_hint: None,
                summary: "Rewind to a checkpoint".to_owned(),
                completer: SlashCompleterKind::None,
            },
            SlashCommandItem {
                name: "cmd1".to_owned(),
                aliases: Vec::new(),
                category: "Cat".to_owned(),
                arg_hint: None,
                summary: "one".to_owned(),
                completer: SlashCompleterKind::None,
            },
            SlashCommandItem {
                name: "cmd2".to_owned(),
                aliases: Vec::new(),
                category: "Cat".to_owned(),
                arg_hint: None,
                summary: "two".to_owned(),
                completer: SlashCompleterKind::None,
            },
            SlashCommandItem {
                name: "cmd3".to_owned(),
                aliases: Vec::new(),
                category: "Cat".to_owned(),
                arg_hint: None,
                summary: "three".to_owned(),
                completer: SlashCompleterKind::None,
            },
            SlashCommandItem {
                name: "cmd4".to_owned(),
                aliases: Vec::new(),
                category: "Cat".to_owned(),
                arg_hint: None,
                summary: "four".to_owned(),
                completer: SlashCompleterKind::None,
            },
            SlashCommandItem {
                name: "cmd5".to_owned(),
                aliases: Vec::new(),
                category: "Cat".to_owned(),
                arg_hint: None,
                summary: "five".to_owned(),
                completer: SlashCompleterKind::None,
            },
        ];
        let files = FileIndex {
            files: vec!["docs/my spec.md".to_owned()],
            ready: true,
        };

        let mut popup = AutocompletePopup::default();
        // 别名匹配：/und -> /rewind
        popup.recompute("/und", 4, &cmds, &[], &[], &[], &files);
        let first = popup.current().expect("alias candidate");
        assert_eq!(first.replacement, "/rewind");
        assert!(first.description.contains("/undo"));

        // 带空格路径用 @"..." 包裹
        popup.recompute("@spec", 5, &cmds, &[], &[], &[], &files);
        let file_hit = popup.current().expect("file candidate");
        assert_eq!(file_hit.display, "@docs/my spec.md");
        assert_eq!(file_hit.replacement, "@\"docs/my spec.md\"");

        // 落在 UTF-8 多字节字符中间的 cursor 不 panic
        popup.recompute("中文测试", 2, &cmds, &[], &[], &[], &files);
        assert!(!popup.visible);

        // 矮终端下滚动渲染（visible_rows = 3, selected = 5）
        popup.recompute("/", 1, &cmds, &[], &[], &[], &files);
        for _ in 0..5 {
            popup.select_next();
        }
        let area = Rect::new(0, 0, 40, 5);
        let mut buf = Buffer::empty(area);
        popup.render(area, &mut buf, &theme);
        assert_eq!(buf.cell((39, 0)).unwrap().symbol(), " ");
        let rows: String = (1..4)
            .map(|y| {
                (0..40)
                    .map(|x| buf.cell((x, y)).unwrap().symbol())
                    .collect::<String>()
            })
            .collect();
        assert!(rows.contains("/rewind"));
    }

    #[test]
    fn approval_overlay_renders_narrow_and_tall_layouts_with_click_targets() {
        let theme = ThemePalette::adaptive(false);
        // 50 列窄屏渲染现代左侧竖条审批卡片，完整展示标题、命令与操作栏且不溢出
        let mut app = ApprovalOverlayState::default();
        app.push(PendingApproval {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c_narrow").unwrap(),
            tool_name: "shell_exec".to_owned(),
            input: serde_json::json!({"command": "echo ok"}),
            capability: CapabilityKind::ProcessExec,
            reason: "allow shell".to_owned(),
        });
        let app_area = Rect::new(0, 0, 50, 9);
        let mut app_buf = Buffer::empty(app_area);
        app.render(app_area, &mut app_buf, &theme, false);
        for y in 0..8 {
            assert_eq!(app_buf.cell((0, y)).unwrap().symbol(), "▎");
        }
        let app_text: String = app_buf
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(app_text.contains("Approval Required"), "{app_text}");
        assert!(app_text.contains("$ echo ok"), "{app_text}");
        assert!(app_text.contains("[y]"), "{app_text}");

        // 高终端下渲染纵向带说明选项列表，并支持精确命中点击区域
        let tall_area = Rect::new(0, 0, 72, 13);
        let mut tall_buf = Buffer::empty(tall_area);
        app.render(tall_area, &mut tall_buf, &theme, false);
        let tall_text: String = tall_buf
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(tall_text.contains("Allow once"), "{tall_text}");
        assert!(tall_text.contains("Allow for session"), "{tall_text}");
        assert!(tall_text.contains("Auto-Edit mode"), "{tall_text}");
        assert_eq!(app.hit_test_option(4, 8), Some(0));
        assert_eq!(app.hit_test_option(4, 11), Some(3));
    }

    #[test]
    fn autocomplete_strips_vendor_prefix_on_narrow_width() {
        let cmds = vec![SlashCommandItem {
            name: "model".to_owned(),
            aliases: Vec::new(),
            category: "Model".to_owned(),
            arg_hint: Some("[model_id]".to_owned()),
            summary: "Switch model".to_owned(),
            completer: SlashCompleterKind::ModelId,
        }];
        let files = FileIndex::default();
        let theme = ThemePalette::adaptive(true);
        let mut model_popup = AutocompletePopup::default();
        let long_model = ModelOption {
            provider_id: "workbuddy-ai".to_owned(),
            model_id: "workbuddy-ai/deepseek-v4.1-flash".to_owned(),
            display_name: "DeepSeek V4.1 Flash".to_owned(),
            protocol: WireProtocol::OpenAiChat,
            context_window: 128_000,
            max_output_tokens: 8_192,
            supports_thinking: true,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: true,
            auth_tag: None,
        };
        let input = "/model deep";
        model_popup.recompute(input, input.len(), &cmds, &[long_model], &[], &[], &files);
        assert_eq!(
            model_popup.current().unwrap().replacement,
            "workbuddy-ai/deepseek-v4.1-flash"
        );
        let narrow_area = Rect::new(0, 0, 44, 4);
        let mut narrow_buf = Buffer::empty(narrow_area);
        model_popup.render(narrow_area, &mut narrow_buf, &theme);
        let line_text: String = (0..44)
            .map(|x| narrow_buf.cell((x, 1)).unwrap().symbol())
            .collect();
        assert!(line_text.contains("deepseek-v4.1-flash"), "{line_text}");
        assert!(!line_text.contains("workbuddy-ai/"), "{line_text}");
    }

    #[test]
    fn generic_mcp_approval_json_preview_is_bounded() {
        let theme = ThemePalette::adaptive(true);
        let giant_payload = "x".repeat(128 * 1024);
        let req = PendingApproval {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("mcp_giant").unwrap(),
            tool_name: "mcp__server__giant_tool".to_owned(),
            input: serde_json::json!({
                "blob": giant_payload,
                "items": (0..500).collect::<Vec<i32>>(),
            }),
            capability: CapabilityKind::Network,
            reason: "MCP external call".to_owned(),
        };
        let preview = build_approval_preview_lines(&req, 80, &theme);
        assert!(
            preview.len() <= MAX_APPROVAL_JSON_PREVIEW_LINES + 1,
            "preview was not bounded: {} lines",
            preview.len()
        );
        let joined: String = preview
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("truncated"), "missing truncation notice");
    }

    #[test]
    fn model_autocomplete_excludes_unauthenticated_models() {
        let cmds = vec![SlashCommandItem {
            name: "model".to_owned(),
            aliases: vec!["m".to_owned()],
            category: "Model".to_owned(),
            arg_hint: Some("[model_id]".to_owned()),
            summary: "Switch model".to_owned(),
            completer: SlashCompleterKind::ModelId,
        }];
        let models = vec![
            ModelOption {
                provider_id: "anthropic".to_owned(),
                model_id: "claude-sonnet-5-6".to_owned(),
                display_name: "Sonnet".to_owned(),
                protocol: WireProtocol::AnthropicMessages,
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                supports_thinking: true,
                input_per_mtok: None,
                output_per_mtok: None,
                auth_ready: false,
                auth_tag: Some("no key".to_owned()),
            },
            ModelOption {
                provider_id: "my-gw".to_owned(),
                model_id: "qwen3-coder".to_owned(),
                display_name: "Qwen3 Coder".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                context_window: 128_000,
                max_output_tokens: 16_000,
                supports_thinking: true,
                input_per_mtok: None,
                output_per_mtok: None,
                auth_ready: true,
                auth_tag: Some("auth.json".to_owned()),
            },
        ];
        let files = FileIndex::default();
        let mut popup = AutocompletePopup::default();
        popup.recompute("/model ", 7, &cmds, &models, &[], &[], &files);
        assert!(popup.visible);
        assert_eq!(popup.items.len(), 1);
        assert_eq!(popup.items[0].replacement, "qwen3-coder");

        popup.recompute("/model my-gw/", 13, &cmds, &models, &[], &[], &files);
        assert!(popup.visible);
        assert_eq!(popup.items[0].replacement, "my-gw/qwen3-coder");
    }

    #[test]
    fn effort_quick_select_renders_distinct_meters_and_styles() {
        let theme = ThemePalette::adaptive(true);
        let qs = QuickSelectOverlayState::new(
            "Thinking Effort (/effort)",
            "effort",
            vec![
                QuickSelectItem {
                    value: "low".to_owned(),
                    label: "low".to_owned(),
                    description: "Low".to_owned(),
                    is_active: false,
                    locked: false,
                },
                QuickSelectItem {
                    value: "high".to_owned(),
                    label: "high".to_owned(),
                    description: "High".to_owned(),
                    is_active: true,
                    locked: false,
                },
                QuickSelectItem {
                    value: "max".to_owned(),
                    label: "max".to_owned(),
                    description: "Max".to_owned(),
                    is_active: false,
                    locked: false,
                },
            ],
        );
        let area = Rect::new(0, 0, 54, 5);
        let mut buf = Buffer::empty(area);
        qs.render(area, &mut buf, &theme);

        let row_str = |y: u16| -> String {
            (0..54)
                .map(|x| buf.cell((x, y)).unwrap().symbol())
                .collect()
        };
        assert!(row_str(1).contains("●○○○○ low"), "{}", row_str(1));
        assert!(row_str(2).contains("✓ ●●●○○ high"), "{}", row_str(2));
        assert!(row_str(3).contains("●●●●● max"), "{}", row_str(3));
        // Unselected rows use per-level distinct dot colors
        assert_eq!(buf.cell((4, 1)).unwrap().style().fg, theme.effort_low.fg);
        assert_eq!(buf.cell((4, 3)).unwrap().style().fg, theme.effort_max.fg);
    }
}
