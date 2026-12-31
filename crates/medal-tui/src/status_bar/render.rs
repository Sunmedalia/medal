//! 状态栏行布局计算、实时预览与各槽位条目渲染。

use medal_protocol::TokenUsage;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::theme::ThemePalette;
use crate::wrap::{
    compact_model_display, display_width, truncate_line_to_width, truncate_str_to_width,
};

use super::widgets::{render_context_widget, render_effort_widget, render_tokens_widget};
use super::{StatusBarConfig, StatusBarLayout, StatusBarView, StatusItemKind, merged_row_items};

const DEFAULT_MODEL_MAX_WIDTH: usize = 26;
const ITEM_SEP: &str = " · ";
const ITEM_SEP_W: usize = 3;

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
        &cfg.left,
        &cfg.right,
        cfg,
        view,
        Rect::new(area.x, area.y, area.width, 1),
        buf,
        theme,
        false,
    );

    if cfg.layout == StatusBarLayout::TwoLine && area.height >= 2 {
        render_status_row(
            &cfg.second_left,
            &cfg.second_right,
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
        &cfg.left,
        &cfg.right,
        cfg,
        &preview,
        Rect::new(area.x, area.y, area.width, 1),
        buf,
        theme,
        true,
    );
    if cfg.layout == StatusBarLayout::TwoLine && area.height >= 2 {
        render_status_row(
            &cfg.second_left,
            &cfg.second_right,
            cfg,
            &preview,
            Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
            buf,
            theme,
            true,
        );
    }
}

#[expect(clippy::too_many_arguments, reason = "internal status row compositor")]
#[allow(clippy::too_many_lines)]
fn render_status_row(
    left_kinds: &[StatusItemKind],
    right_kinds: &[StatusItemKind],
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    is_preview: bool,
) {
    let w = usize::from(row_rect.width);
    if w == 0 {
        return;
    }
    let outer_pad = if w <= 10 { 0usize } else { 2usize };
    let avail = w.saturating_sub(outer_pad.saturating_mul(2));

    // 去重并保持 left 优先于 right
    let mut clean_left = Vec::with_capacity(left_kinds.len());
    for &k in left_kinds {
        if k != StatusItemKind::Help && !clean_left.contains(&k) {
            clean_left.push(k);
        }
    }
    let mut clean_right = Vec::with_capacity(right_kinds.len());
    for &k in right_kinds {
        if k != StatusItemKind::Help && !clean_left.contains(&k) && !clean_right.contains(&k) {
            clean_right.push(k);
        }
    }

    let merged = merged_row_items(&clean_left, &clean_right);
    let model_in_right = clean_right.contains(&StatusItemKind::Model);
    let mut model_budget = compute_row_model_budget(
        &merged,
        !clean_left.is_empty() && !clean_right.is_empty(),
        cfg,
        view,
        theme,
        is_preview,
        avail,
    );

    let mut left_spans: Vec<Span<'static>> = Vec::new();
    let mut left_used = 0usize;
    let mut left_count = 0usize;
    for &kind in &clean_left {
        let Some(spans) = format_status_item(kind, cfg, view, theme, is_preview, model_budget)
        else {
            continue;
        };
        let block_w: usize = spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();
        let needed = if left_count == 0 {
            block_w
        } else {
            ITEM_SEP_W.saturating_add(block_w)
        };
        if left_count > 0 && left_used.saturating_add(needed) > avail {
            continue;
        }
        if left_count > 0 {
            left_spans.push(Span::styled(ITEM_SEP, theme.dim));
            left_used = left_used.saturating_add(ITEM_SEP_W);
        }
        left_spans.extend(spans);
        left_used = left_used.saturating_add(block_w);
        left_count += 1;
    }

    let min_gap = if left_count > 0 { 2usize } else { 0usize };
    let right_avail = avail.saturating_sub(left_used).saturating_sub(min_gap);
    if model_in_right && right_avail >= 4 {
        model_budget = model_budget.min(right_avail);
    }

    let mut right_spans: Vec<Span<'static>> = Vec::new();
    let mut right_used = 0usize;
    let mut right_count = 0usize;
    for &kind in &clean_right {
        let Some(spans) = format_status_item(kind, cfg, view, theme, is_preview, model_budget)
        else {
            continue;
        };
        let block_w: usize = spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();
        let needed = if right_count == 0 {
            block_w
        } else {
            ITEM_SEP_W.saturating_add(block_w)
        };
        if (left_count > 0 || right_count > 0) && right_used.saturating_add(needed) > right_avail {
            continue;
        }
        if right_count > 0 {
            right_spans.push(Span::styled(ITEM_SEP, theme.dim));
            right_used = right_used.saturating_add(ITEM_SEP_W);
        }
        right_spans.extend(spans);
        right_used = right_used.saturating_add(block_w);
        right_count += 1;
    }

    if left_count == 0 && right_count == 0 {
        return;
    }

    let mut line_spans = Vec::new();
    if outer_pad > 0 {
        line_spans.push(Span::raw(" ".repeat(outer_pad)));
    }
    line_spans.extend(left_spans);
    if right_count > 0 {
        let gap = avail.saturating_sub(left_used).saturating_sub(right_used);
        if gap > 0 {
            line_spans.push(Span::raw(" ".repeat(gap)));
        }
        line_spans.extend(right_spans);
    }

    truncate_line_to_width(&Line::from(line_spans), row_rect.width).render(row_rect, buf);
}

fn compute_row_model_budget(
    kinds: &[StatusItemKind],
    has_split_gap: bool,
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    theme: &ThemePalette,
    is_preview: bool,
    avail: usize,
) -> usize {
    let Some(model_pos) = kinds.iter().position(|&k| k == StatusItemKind::Model) else {
        return DEFAULT_MODEL_MAX_WIDTH;
    };
    let mut widths: Vec<(usize, usize)> = Vec::new();
    for (idx, &k) in kinds.iter().enumerate() {
        if k == StatusItemKind::Model {
            continue;
        }
        if let Some(spans) =
            format_status_item(k, cfg, view, theme, is_preview, DEFAULT_MODEL_MAX_WIDTH)
        {
            let block_w: usize = spans
                .iter()
                .map(|s| display_width(s.content.as_ref()))
                .sum();
            widths.push((idx, block_w));
        }
    }

    let desired_min = crate::wrap::strip_model_vendor(view.model_id)
        .map_or_else(
            || display_width(view.model_id),
            |(_, short)| display_width(short),
        )
        .clamp(8, DEFAULT_MODEL_MAX_WIDTH);
    loop {
        let non_model_sum: usize = widths.iter().map(|(_, w)| *w).sum();
        let visible_blocks = widths.len().saturating_add(1);
        let sep_count = visible_blocks.saturating_sub(1);
        let sep_cols = if has_split_gap && sep_count > 0 {
            sep_count.saturating_mul(ITEM_SEP_W).saturating_sub(1)
        } else {
            sep_count.saturating_mul(ITEM_SEP_W)
        };
        let used_without_model = non_model_sum.saturating_add(sep_cols);
        let rem = avail.saturating_sub(used_without_model);
        if rem >= desired_min {
            return DEFAULT_MODEL_MAX_WIDTH.min(rem);
        }
        if let Some((last_idx, _)) = widths.last().copied()
            && last_idx > model_pos
        {
            widths.pop();
            continue;
        }
        return DEFAULT_MODEL_MAX_WIDTH.min(rem.max(8));
    }
}

fn format_status_item(
    kind: StatusItemKind,
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    theme: &ThemePalette,
    is_preview: bool,
    model_max_width: usize,
) -> Option<Vec<Span<'static>>> {
    match kind {
        StatusItemKind::Mode => {
            let (mode, style) = theme.policy_badge(view.policy_mode);
            Some(vec![Span::styled(mode, style)])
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
                    compact_model_display(view.model_id, model_max_width),
                    theme.dim,
                )])
            } else {
                Some(vec![Span::styled("No API key", theme.warn)])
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
            format!("⌂ {}", truncate_str_to_width(view.workspace_name, 18)),
            theme.dim,
        )]),
        StatusItemKind::Git => view
            .git_branch
            .filter(|b| !b.is_empty())
            .map(|b| vec![Span::styled(format!("⎇ {b}"), theme.dim)]),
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
                    format!("⚙ {}", truncate_str_to_width(summary, 20)),
                    theme.info,
                )])
            } else if view.bg_job_count > 0 {
                let label = if view.bg_job_count == 1 {
                    "⚙ 1 bg".to_owned()
                } else {
                    format!("⚙ {} bg", view.bg_job_count)
                };
                Some(vec![Span::styled(label, theme.info)])
            } else {
                None
            }
        }
        StatusItemKind::Help => None,
    }
}
