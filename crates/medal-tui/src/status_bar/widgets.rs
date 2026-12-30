//! 状态栏仪表盘组件：上下文进度图、推理 Effort 强度指示与 Token 堆叠条。

use medal_core::ThinkingMode;
use medal_protocol::TokenUsage;
use ratatui::text::Span;

use crate::theme::ThemePalette;
use crate::transcript::allocate_stacked_cells;

use super::{ContextChartStyle, EffortChartStyle, StatusBarConfig, TokenChartStyle};

/// 渲染上下文窗口占用图形指示器（支持条状图、圆圈图、圆点图、刻度条与纯文本）。
pub fn render_context_widget(
    pct: u8,
    estimated_tokens: u64,
    window: u64,
    cfg: &StatusBarConfig,
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let clamped = pct.min(100);
    let fill_style = if clamped >= 85 {
        theme.ctx_danger
    } else if clamped >= 70 {
        theme.ctx_warn
    } else {
        theme.ctx_ok
    };
    let bar_w = usize::from(cfg.context_bar_width.clamp(4, 16));
    let mut spans = match cfg.context_style {
        ContextChartStyle::Bar => render_smooth_bar(clamped, bar_w, fill_style, theme),
        ContextChartStyle::Ring => {
            let glyph = match clamped {
                0 => "○",
                1..=30 => "◔",
                31..=60 => "◑",
                61..=89 => "◕",
                _ => "●",
            };
            vec![
                Span::styled(glyph, fill_style),
                Span::styled(format!(" {clamped}%"), theme.dim),
            ]
        }
        ContextChartStyle::Dots => {
            let filled = if clamped == 0 {
                0
            } else {
                usize::from(clamped).div_ceil(20).min(5)
            };
            let empty = 5usize.saturating_sub(filled);
            vec![
                Span::styled("●".repeat(filled), fill_style),
                Span::styled("○".repeat(empty), theme.gauge_track),
                Span::styled(format!(" {clamped}%"), theme.dim),
            ]
        }
        ContextChartStyle::Gauge => {
            let filled = usize::from(clamped) * bar_w / 100;
            let rem = (usize::from(clamped) * bar_w) % 100;
            let has_tip = clamped > 0 && filled < bar_w && (filled == 0 || rem >= 50);
            let empty = bar_w
                .saturating_sub(filled)
                .saturating_sub(usize::from(has_tip));
            let mut v = Vec::new();
            if filled > 0 {
                v.push(Span::styled("━".repeat(filled), fill_style));
            }
            if has_tip {
                v.push(Span::styled("╸", fill_style));
            }
            if empty > 0 {
                v.push(Span::styled("─".repeat(empty), theme.gauge_track));
            }
            v.push(Span::styled(format!(" {clamped}%"), theme.dim));
            v
        }
        ContextChartStyle::Text => vec![Span::styled(format!("{clamped}% ctx"), fill_style)],
    };

    if cfg.context_show_tokens && window > 0 {
        spans.push(Span::styled(
            format!(
                " ({}/{})",
                compact_tokens(estimated_tokens),
                compact_tokens(window)
            ),
            theme.dim,
        ));
    }
    spans
}

fn render_smooth_bar(
    pct: u8,
    bar_w: usize,
    fill_style: ratatui::style::Style,
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    const PARTIALS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let total_eighths = bar_w.saturating_mul(8);
    let mut filled_eighths = usize::from(pct).saturating_mul(total_eighths) / 100;
    if pct > 0 && filled_eighths == 0 {
        filled_eighths = 1;
    }
    let full = (filled_eighths / 8).min(bar_w);
    let partial = if full < bar_w { filled_eighths % 8 } else { 0 };
    let has_partial = partial > 0;
    let empty = bar_w
        .saturating_sub(full)
        .saturating_sub(usize::from(has_partial));

    let mut spans = Vec::new();
    if full > 0 {
        spans.push(Span::styled("█".repeat(full), fill_style));
    }
    if has_partial {
        spans.push(Span::styled(PARTIALS[partial], fill_style));
    }
    if empty > 0 {
        spans.push(Span::styled("░".repeat(empty), theme.gauge_track));
    }
    spans.push(Span::styled(format!(" {pct}%"), theme.dim));
    spans
}

/// 将推理强度字符串解析为 `0..=5` 档位（`0=off`, `1=low`, `2=medium`, `3=high`, `4=xhigh`, `5=max`）。
pub fn effort_level_from_str(raw: &str) -> usize {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" => 0,
        "low" => 1,
        "high" => 3,
        "xhigh" | "x-high" => 4,
        "max" => 5,
        // medium / med / fallback
        _ => 2,
    }
}

/// 解析思考模式与强度文本为 `(档位 0..=5, 展示标签)`。
pub fn effort_level_and_label(thinking: ThinkingMode, effort: Option<&str>) -> (usize, String) {
    match thinking {
        ThinkingMode::Disabled => (0, "off".to_owned()),
        ThinkingMode::Budget { budget_tokens } => {
            let lvl = if budget_tokens < 2_048 {
                1
            } else if budget_tokens < 8_192 {
                2
            } else if budget_tokens < 16_384 {
                3
            } else if budget_tokens < 32_768 {
                4
            } else {
                5
            };
            (lvl, format!("b:{budget_tokens}"))
        }
        ThinkingMode::Adaptive { .. } => {
            let text = effort.unwrap_or("medium");
            (effort_level_from_str(text), text.to_owned())
        }
    }
}

/// 渲染推理 Effort 图形指示（按不同档位区分颜色、修饰符与图形徽标）。
pub fn render_effort_widget(
    thinking: ThinkingMode,
    effort: Option<&str>,
    style: EffortChartStyle,
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let (level, label) = effort_level_and_label(thinking, effort);
    let (icon, meter_style, label_style) = theme.effort_badge(level);

    match style {
        EffortChartStyle::Dots => {
            let mut v = Vec::new();
            if level > 0 {
                v.push(Span::styled("●".repeat(level), meter_style));
            }
            if level < 5 {
                v.push(Span::styled("○".repeat(5 - level), theme.gauge_track));
            }
            v.push(Span::styled(format!(" {label}"), label_style));
            v
        }
        EffortChartStyle::Bars => {
            const BARS: [&str; 5] = ["▁", "▂", "▃", "▄", "▅"];
            let mut v = Vec::new();
            let active: String = BARS[..level].concat();
            let rest: String = BARS[level..].concat();
            if !active.is_empty() {
                v.push(Span::styled(active, meter_style));
            }
            if !rest.is_empty() {
                v.push(Span::styled(rest, theme.gauge_track));
            }
            v.push(Span::styled(format!(" {label}"), label_style));
            v
        }
        EffortChartStyle::Text => vec![Span::styled(format!("{icon} {label}"), label_style)],
    }
}

/// 渲染累计 Token 消耗指示（支持缓存/输入/输出占比条、紧凑模式、总量与详情）。
pub fn render_tokens_widget(
    usage: TokenUsage,
    style: TokenChartStyle,
    theme: &ThemePalette,
) -> Option<Vec<Span<'static>>> {
    let total_in = usage.total_input_tokens();
    let total_out = usage.output_tokens;
    let total = total_in.saturating_add(total_out);
    if total == 0 {
        return None;
    }
    let hit_pct = usage
        .cache_read_tokens
        .saturating_mul(100)
        .checked_div(total_in)
        .unwrap_or(0);

    let spans = match style {
        TokenChartStyle::Bar => {
            let mut v = vec![Span::styled(
                format!(
                    "↑{} ↓{} ",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                ),
                theme.dim,
            )];
            v.extend(render_token_stacked_bar(usage, 6, theme));
            v
        }
        TokenChartStyle::Compact => {
            let text = if usage.cache_read_tokens > 0 {
                format!(
                    "↑{} ↓{} ({hit_pct}%⚡)",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                )
            } else {
                format!(
                    "↑{} ↓{}",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                )
            };
            vec![Span::styled(text, theme.dim)]
        }
        TokenChartStyle::Total => vec![Span::styled(
            format!("{} tok", compact_tokens(total)),
            theme.dim,
        )],
        TokenChartStyle::Detailed => {
            let text = if usage.cache_read_tokens > 0 {
                format!(
                    "in:{} out:{} {hit_pct}%⚡",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                )
            } else {
                format!(
                    "in:{} out:{}",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                )
            };
            vec![Span::styled(text, theme.dim)]
        }
    };
    Some(spans)
}

pub(super) fn render_token_stacked_bar(
    usage: TokenUsage,
    width: usize,
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let cached = usage.cache_read_tokens;
    let uncached_in = usage.input_tokens.saturating_add(usage.cache_write_tokens);
    let out = usage.output_tokens;
    let [c_len, i_len, o_len] = allocate_stacked_cells(&[cached, uncached_in, out], width);

    let mut spans = Vec::new();
    if c_len > 0 {
        spans.push(Span::styled("▓".repeat(c_len), theme.token_cache));
    }
    if i_len > 0 {
        spans.push(Span::styled("█".repeat(i_len), theme.token_in));
    }
    if o_len > 0 {
        spans.push(Span::styled("▒".repeat(o_len), theme.token_out));
    }
    let rem = width.saturating_sub(c_len + i_len + o_len);
    if rem > 0 {
        spans.push(Span::styled("░".repeat(rem), theme.gauge_track));
    }
    spans
}

#[allow(clippy::cast_precision_loss)]
fn compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}
