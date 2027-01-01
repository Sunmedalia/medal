//! 状态栏行布局计算、实时预览与各槽位条目渲染。

use medal_protocol::{PolicyMode, TokenUsage};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::theme::ThemePalette;
use crate::wrap::{
    compact_model_display, display_width, truncate_line_to_width, truncate_str_to_width,
};

use super::widgets::{render_context_widget, render_effort_widget, render_tokens_widget};
use super::{StatusBarConfig, StatusBarLayout, StatusBarView, StatusItemKind};

const DEFAULT_MODEL_MAX_WIDTH: usize = 26;

/// 根据状态栏配置与当前交互状态计算应占终端行数（`0` / `1` / `2`）。
pub fn desired_status_bar_height(
    cfg: &StatusBarConfig,
    has_overlay: bool,
    ctrl_c_armed: bool,
    esc_armed: bool,
) -> u16 {
    if has_overlay {
        return 0;
    }
    if ctrl_c_armed || esc_armed {
        return 1;
    }
    if !cfg.enabled {
        return 0;
    }
    match cfg.layout {
        StatusBarLayout::SingleLine => 1,
        StatusBarLayout::TwoLine => 2,
    }
}

/// 将自定义底部状态栏渲染进给定 `area`（支持 1 行与 2 行自适应）。
pub fn render_status_bar(
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if view.ctrl_c_armed || view.esc_armed {
        let msg = if view.ctrl_c_armed {
            "  Ctrl+C again to exit"
        } else {
            "  Esc again to rewind"
        };
        truncate_line_to_width(&Line::from(Span::styled(msg, theme.warn)), area.width)
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        return;
    }
    if !cfg.enabled {
        return;
    }

    render_status_row(
        [&cfg.left, &cfg.right],
        cfg,
        view,
        Rect::new(area.x, area.y, area.width, 1),
        buf,
        theme,
        false,
    );

    if cfg.layout == StatusBarLayout::TwoLine && area.height >= 2 {
        render_status_row(
            [&cfg.second_left, &cfg.second_right],
            cfg,
            view,
            Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
            buf,
            theme,
            false,
        );
    }
}

/// 在 `/statusbar` 定制浮窗顶部渲染实时预览效果（空闲零消耗时自动填充示例数据以便直观预览图表）。
pub fn render_status_bar_preview(
    cfg: &StatusBarConfig,
    live_view: &StatusBarView<'_>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if !cfg.enabled {
        let msg = "  Status bar hidden (toggle Enabled below to show)";
        truncate_line_to_width(&Line::from(Span::styled(msg, theme.dim)), area.width)
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        return;
    }
    let sample_usage = if live_view.cumulative_usage.total_input_tokens() == 0
        && live_view.cumulative_usage.output_tokens == 0
    {
        TokenUsage {
            input_tokens: 4_000,
            cache_read_tokens: 8_400,
            cache_write_tokens: 0,
            output_tokens: 3_200,
        }
    } else {
        live_view.cumulative_usage
    };
    let preview_window = if live_view.context_window == 0 {
        200_000
    } else {
        live_view.context_window
    };
    let preview_pct = if live_view.context_utilization_percent == 0 {
        42
    } else {
        live_view.context_utilization_percent
    };
    let preview_est = if live_view.context_estimated_tokens == 0 {
        preview_window.saturating_mul(u64::from(preview_pct)) / 100
    } else {
        live_view.context_estimated_tokens
    };
    let preview = StatusBarView {
        context_utilization_percent: preview_pct,
        context_estimated_tokens: preview_est,
        context_window: preview_window,
        cumulative_usage: sample_usage,
        estimated_cost_usd: live_view
            .estimated_cost_usd
            .filter(|c| c.is_finite() && *c > 0.0)
            .or(Some(0.042)),
        ctrl_c_armed: false,
        esc_armed: false,
        ..live_view.clone()
    };

    render_status_row(
        [&cfg.left, &cfg.right],
        cfg,
        &preview,
        Rect::new(area.x, area.y, area.width, 1),
        buf,
        theme,
        true,
    );
    if cfg.layout == StatusBarLayout::TwoLine && area.height >= 2 {
        render_status_row(
            [&cfg.second_left, &cfg.second_right],
            cfg,
            &preview,
            Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
            buf,
            theme,
            true,
        );
    }
}

fn render_status_row(
    groups: [&[StatusItemKind]; 2],
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    is_preview: bool,
) {
    let width = usize::from(row_rect.width);
    let pad = if width <= 10 { 0 } else { 2 };
    let available = width - pad * 2;

    // 保留旧配置中的分组顺序，两组从行首连续排布。
    let mut items: Vec<StatusBlock> = Vec::new();
    for &kind in groups.into_iter().flatten() {
        if items.iter().any(|item| item.kind == kind) {
            continue;
        }
        if let Some(spans) = format_status_item(kind, cfg, view, theme, is_preview) {
            items.push(StatusBlock { kind, spans });
        }
    }

    if items.len() > 1 {
        items.retain(|item| item.kind != StatusItemKind::Git || item.width() <= available);
    }
    let mut used = row_width(&items);
    if used > available
        && view.provider_ready
        && let Some(item) = items.iter_mut().find(|i| i.kind == StatusItemKind::Model)
        && let Some((_, short)) = crate::wrap::strip_model_vendor(view.model_id)
    {
        item.spans = vec![Span::styled(
            truncate_str_to_width(short, DEFAULT_MODEL_MAX_WIDTH),
            theme.info,
        )];
        used = row_width(&items);
    }
    while used > available && items.len() > 1 {
        let Some((idx, item)) = items
            .iter()
            .enumerate()
            .rev()
            .min_by_key(|(_, item)| item.priority(view))
        else {
            break;
        };
        let excess = used - available;
        // 先缩短模型名，再考虑隐藏上下文。不要为费用等次要字段挤压模型名。
        if item.kind == StatusItemKind::Context
            && view.provider_ready
            && let Some(model) = items.iter().position(|i| i.kind == StatusItemKind::Model)
        {
            let budget = items[model].width().saturating_sub(excess);
            if budget >= 8 {
                items[model].spans = vec![Span::styled(
                    compact_model_display(view.model_id, budget),
                    theme.info,
                )];
                break;
            }
        }
        let room = item.width().saturating_sub(excess);
        if item.kind == StatusItemKind::Git && room >= 10 {
            let branch = view.git_branch.unwrap_or_default();
            items[idx].spans = vec![Span::styled(
                format!("({})", truncate_str_to_width(branch, room - 2)),
                theme.dim,
            )];
        } else if item.kind == StatusItemKind::Model && room >= 6 && view.provider_ready {
            items[idx].spans = vec![Span::styled(
                compact_model_display(view.model_id, room),
                theme.info,
            )];
        } else {
            items.remove(idx);
        }
        used = row_width(&items);
    }

    let mut spans = vec![Span::raw(" ".repeat(pad))];
    let mut prev = None;
    for item in &items {
        let sep = separator(prev, item);
        if !sep.is_empty() {
            spans.push(Span::styled(sep, theme.dim));
        }
        spans.extend(item.spans.iter().cloned());
        prev = Some(item);
    }
    truncate_line_to_width(&Line::from(spans), row_rect.width).render(row_rect, buf);
}

struct StatusBlock {
    kind: StatusItemKind,
    spans: Vec<Span<'static>>,
}

impl StatusBlock {
    fn width(&self) -> usize {
        self.spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum()
    }

    fn priority(&self, view: &StatusBarView<'_>) -> u8 {
        use StatusItemKind as K;
        match self.kind {
            K::Sandbox => 12,
            K::Mode if view.policy_mode != PolicyMode::Standard => 11,
            K::Context if view.context_utilization_percent >= 85 => 10,
            K::Model => 9,
            K::Context => 8,
            K::BackgroundJobs => 7,
            K::Effort => 6,
            K::Mode => 5,
            K::Workspace => 4,
            K::Git => 3,
            K::Session | K::ScreenMode => 2,
            K::Tokens => 1,
            K::Cost | K::Help => 0,
        }
    }
}

fn separator(prev: Option<&StatusBlock>, item: &StatusBlock) -> &'static str {
    let Some(prev) = prev else { return "" };
    if matches!(
        (prev.kind, item.kind),
        (StatusItemKind::Model, StatusItemKind::Effort)
            | (StatusItemKind::Workspace, StatusItemKind::Git)
    ) {
        " "
    } else {
        " · "
    }
}

fn row_width(items: &[StatusBlock]) -> usize {
    let mut prev = None;
    let mut width = 0;
    for item in items {
        width += display_width(separator(prev, item)) + item.width();
        prev = Some(item);
    }
    width
}

fn format_status_item(
    kind: StatusItemKind,
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    theme: &ThemePalette,
    is_preview: bool,
) -> Option<Vec<Span<'static>>> {
    match kind {
        StatusItemKind::Mode => {
            let (mode, style) = theme.policy_badge(view.policy_mode);
            let label = view.approver.map_or_else(
                || mode.to_owned(),
                |name| format!("{mode} · reviewer {name}"),
            );
            Some(vec![Span::styled(label, style)])
        }
        StatusItemKind::Sandbox => {
            if view.sandbox_enabled {
                None
            } else {
                Some(vec![Span::styled("sandbox off", theme.warn)])
            }
        }
        StatusItemKind::Model => {
            if view.provider_ready {
                Some(vec![Span::styled(
                    compact_model_display(view.model_id, DEFAULT_MODEL_MAX_WIDTH),
                    theme.info,
                )])
            } else {
                Some(vec![Span::styled("No API key", theme.dim)])
            }
        }
        StatusItemKind::Effort => {
            if !view.provider_ready && !is_preview {
                return None;
            }
            Some(render_effort_widget(
                view.thinking,
                view.effort,
                cfg.effort_style,
                theme,
            ))
        }
        StatusItemKind::Context => {
            let pct = view.context_utilization_percent;
            if pct == 0 && !is_preview {
                return None;
            }
            Some(render_context_widget(
                pct,
                view.context_estimated_tokens,
                view.context_window,
                cfg,
                theme,
            ))
        }
        StatusItemKind::Tokens => {
            render_tokens_widget(view.cumulative_usage, cfg.tokens_style, theme)
        }
        StatusItemKind::Cost => view
            .estimated_cost_usd
            .filter(|c| c.is_finite() && *c > 0.0)
            .map(|cost| vec![Span::styled(format!("${cost:.3}"), theme.dim)]),
        StatusItemKind::Workspace => Some(vec![Span::styled(
            truncate_str_to_width(view.workspace_name, 18),
            theme.normal,
        )]),
        StatusItemKind::Git => view
            .git_branch
            .filter(|b| !b.is_empty())
            .map(|b| vec![Span::styled(format!("({b})"), theme.dim)]),
        StatusItemKind::Session => {
            let s = view.session_id.to_string();
            Some(vec![Span::styled(
                format!("#{}", &s[..s.len().min(6)]),
                theme.dim,
            )])
        }
        StatusItemKind::ScreenMode => {
            let (lbl, st) = if view.is_fullscreen {
                ("FULL", theme.info)
            } else {
                ("INLINE", theme.dim)
            };
            Some(vec![Span::styled(lbl, st)])
        }
        StatusItemKind::BackgroundJobs => {
            if let Some(summary) = view.bg_jobs_summary.filter(|s| !s.trim().is_empty()) {
                Some(vec![Span::styled(
                    truncate_str_to_width(summary, 20),
                    theme.info,
                )])
            } else if view.bg_job_count > 0 {
                let label = if view.bg_job_count == 1 {
                    "1 job".to_owned()
                } else {
                    format!("{} jobs", view.bg_job_count)
                };
                Some(vec![Span::styled(label, theme.info)])
            } else {
                None
            }
        }
        StatusItemKind::Help => None,
    }
}
