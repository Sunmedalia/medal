//! 输入框内联自动补全浮窗（`/` 命令、静态/动态参数与 `@file`）。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::chrome::{render_box_bottom_hints, render_box_top};
use crate::theme::ThemePalette;
use crate::wrap::{display_width, strip_model_vendor, truncate_str_to_width};

use super::fuzzy::{fuzzy_score, highlight_matched_str, score_matches};
use super::indexer::FileIndex;
use super::{ModelOption, SessionOption, SlashCommandItem, SlashCompleterKind};

const MAX_POPUP_ROWS: usize = 6;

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
                complete_file_items(files, needle, true),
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
        let header_title = match self.kind {
            AutocompleteKind::SlashCommand => "Commands",
            AutocompleteKind::SlashArg => "Arguments",
            AutocompleteKind::AtFile => "Files",
            AutocompleteKind::None => "Completions",
        };
        let badge = format!("{}/{}", self.selected + 1, self.items.len());
        render_box_top(
            area,
            buf,
            header_title,
            Some((&badge, theme.dim)),
            theme.rule,
            theme.brand,
        );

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

        render_box_bottom_hints(
            area,
            buf,
            &[
                ("↑/↓", "move"),
                ("Enter", "select"),
                ("Tab", "complete"),
                ("Esc", "dismiss"),
            ],
            theme.rule,
            theme,
        );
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
        let marker = if is_sel { "› " } else { "  " };
        let marker_style = if is_sel {
            theme.selection_marker
        } else {
            theme.dim
        };

        let left_budget = if item.description.is_empty() {
            inner_w.saturating_sub(2)
        } else {
            (inner_w * 58 / 100).max(20).min(inner_w.saturating_sub(2))
        };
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
        let left_w: usize = 2 + left_spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum::<usize>();

        let mut spans = vec![Span::raw("  "), Span::styled(marker, marker_style)];
        spans.append(&mut left_spans);

        let gap = if self.kind == AutocompleteKind::SlashCommand && inner_w >= 32 {
            18usize.saturating_sub(left_w).max(2)
        } else {
            2
        };
        let right_budget = inner_w.saturating_sub(left_w + gap);
        if right_budget > 4 && !item.description.is_empty() {
            spans.push(Span::styled(" ".repeat(gap), base_style));
            let desc = truncate_str_to_width(&item.description, right_budget);
            let used = left_w + gap + display_width(&desc);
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
        spans.push(Span::raw("  "));
        Line::from(spans).render(row_rect, buf);
    }
}

fn complete_slash_commands(commands: &[SlashCommandItem], needle: &str) -> Vec<CompletionItem> {
    let mut scored: Vec<(i32, CompletionItem)> = commands
        .iter()
        .filter_map(|cmd| {
            let base_desc = &cmd.summary;
            if let Some((score, idxs)) = fuzzy_score(&cmd.name, needle) {
                // 偏移 +1 跳过前导 '/'
                let shifted = idxs.into_iter().map(|i| i + 1).collect();
                return Some((
                    score,
                    CompletionItem {
                        display: format!("/{}", cmd.name),
                        replacement: format!("/{}", cmd.name),
                        description: base_desc.clone(),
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
            out.extend(complete_file_items(files, &needle, false));
            (out, false)
        }
        SlashCompleterKind::FilePath => (complete_file_items(files, &needle, false), false),
        SlashCompleterKind::None => (Vec::new(), false),
        other => (static_arg_candidates(other, &needle), false),
    }
}

#[allow(clippy::too_many_lines)]
fn static_arg_candidates(completer: SlashCompleterKind, needle: &str) -> Vec<CompletionItem> {
    match completer {
        SlashCompleterKind::PolicyMode => filter_static_choices(
            &[
                ("standard", "Ask on write & shell (sandboxed)"),
                ("plan", "Read-only planning mode (sandboxed)"),
                ("auto-edit", "Auto-approve workspace edits (sandboxed)"),
                ("auto", "Skip Ask prompts inside OS sandbox"),
                ("sandbox-yolo", "Skip Ask & soft Deny inside OS sandbox"),
                ("yolo", "No OS sandbox & no approvals (Codex --yolo)"),
            ],
            needle,
        ),
        SlashCompleterKind::YoloArg => filter_static_choices(
            &[
                ("on", "Enable unrestricted YOLO mode (no OS sandbox)"),
                ("off", "Disable YOLO mode and restore OS sandbox"),
                ("status", "Show current YOLO & OS sandbox status"),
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
        SlashCompleterKind::SandboxAction => filter_choices_with_cont(
            &[
                ("status", "Inspect active OS sandbox boundaries", false),
                ("git-write", "Toggle .git write access (on|off)", true),
                (
                    "allow-write",
                    "Allow writes to an extra host directory",
                    true,
                ),
                (
                    "allow-read",
                    "Exempt a host path from secret read-deny",
                    true,
                ),
                (
                    "allow-socket",
                    "Allow connecting to a host Unix socket",
                    true,
                ),
                (
                    "reset",
                    "Reset runtime sandbox overrides to defaults",
                    false,
                ),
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
        SlashCompleterKind::SkillAction => filter_choices_with_cont(
            &[
                ("list", "List discovered Agent Skills", false),
                ("show", "Inspect details of a skill", true),
                ("reload", "Rescan skills, memory & custom commands", false),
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

fn complete_file_items(files: &FileIndex, needle: &str, mention: bool) -> Vec<CompletionItem> {
    let limit = if mention { 60 } else { 40 };
    // 堆顶是当前最差候选。按得分降序、路径升序保留前 limit 项。
    let mut best = BinaryHeap::with_capacity(limit);
    for path in &files.files {
        if mention
            && needle.is_empty()
            && (path.starts_with('.') || path.trim_end_matches('/').contains('/'))
        {
            continue;
        }
        let Some(score) = score_matches(path, needle, |_| {}) else {
            continue;
        };
        let key = (Reverse(score), path);
        if best.len() < limit {
            best.push(key);
        } else if let Some(mut worst) = best.peek_mut()
            && key < *worst
        {
            *worst = key;
        }
    }
    best.into_sorted_vec()
        .into_iter()
        .map(|(_, path)| {
            let mut indices = Vec::new();
            score_matches(path, needle, |index| indices.push(index));
            let display = if mention {
                for index in &mut indices {
                    *index += 1;
                }
                format!("@{path}")
            } else {
                path.clone()
            };
            let replacement = if mention && path.chars().any(char::is_whitespace) {
                format!("@\"{path}\"")
            } else {
                display.clone()
            };
            let is_dir = path.ends_with('/');
            CompletionItem {
                display,
                replacement,
                description: String::new(),
                match_indices: indices,
                append_space: mention && !is_dir,
                continues_input: mention || is_dir,
            }
        })
        .collect()
}

#[test]
fn top_files_keep_order_and_unicode_highlights() {
    let files = FileIndex {
        files: (0..150).rev().map(|i| format!("目录/Ab {i}.rs")).collect(),
        ready: true,
    };
    for (mention, limit) in [(true, 60), (false, 40)] {
        let actual = complete_file_items(&files, "录a", mention);
        let mut expected = files.files.clone();
        expected.sort_by_key(|path| (path.len(), path.clone()));
        assert_eq!(actual.len(), limit);
        for (item, path) in actual.iter().zip(expected) {
            if mention {
                assert_eq!(item.display, format!("@{path}"));
                assert_eq!(item.match_indices, [2, 4]);
            } else {
                assert_eq!(item.display, path);
                assert_eq!(item.match_indices, [1, 3]);
            }
        }
    }
}
