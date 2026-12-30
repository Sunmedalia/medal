use super::{
    ContextBreakdown, MetaLine, ThemePalette, extend_hard_lines, format_compact_tokens, wrap_line,
};

fn context_ring_icon(pct: u8) -> &'static str {
    match pct {
        0 => "○",
        1..=30 => "◔",
        31..=60 => "◑",
        61..=89 => "◕",
        _ => "●",
    }
}

fn push_bar_segment(
    spans: &mut Vec<ratatui::text::Span<'static>>,
    count: usize,
    glyph: &str,
    style: ratatui::style::Style,
) {
    if count > 0 {
        spans.push(ratatui::text::Span::styled(glyph.repeat(count), style));
    }
}

pub(crate) fn allocate_stacked_cells<const N: usize>(
    counts: &[u64; N],
    total_cells: usize,
) -> [usize; N] {
    let mut out = [0usize; N];
    let sum: u64 = counts.iter().copied().sum();
    if total_cells == 0 || sum == 0 {
        return out;
    }
    let nonzero = counts.iter().filter(|&&v| v > 0).count();
    let give_floor = total_cells >= nonzero;
    let mut remaining = total_cells;
    if give_floor {
        for (idx, &val) in counts.iter().enumerate() {
            if val > 0 {
                out[idx] = 1;
            }
        }
        remaining = remaining.saturating_sub(nonzero);
    }
    if remaining == 0 {
        return out;
    }

    let sum_128 = u128::from(sum);
    let rem_128 = remaining as u128;
    let mut rems: [(usize, u128); N] = [(0, 0); N];
    let mut extra_used = 0usize;
    for (idx, &val) in counts.iter().enumerate() {
        if val == 0 {
            rems[idx] = (idx, 0);
            continue;
        }
        let num = u128::from(val) * rem_128;
        let base = usize::try_from(num / sum_128).unwrap_or(remaining);
        out[idx] = out[idx].saturating_add(base);
        extra_used = extra_used.saturating_add(base);
        rems[idx] = (idx, num % sum_128);
    }

    if extra_used < remaining {
        rems.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (idx, _) in rems {
            if extra_used >= remaining {
                break;
            }
            if counts[idx] > 0 {
                out[idx] += 1;
                extra_used += 1;
            }
        }
    }
    out
}

pub(super) fn render_context_report(
    out: &mut Vec<MetaLine>,
    bd: &ContextBreakdown,
    width: u16,
    theme: &ThemePalette,
) {
    let mut lines = Vec::new();
    render_context_report_lines(&mut lines, bd, width, theme);
    extend_hard_lines(out, lines);
}

fn render_context_report_lines(
    out: &mut Vec<ratatui::text::Line<'static>>,
    bd: &ContextBreakdown,
    width: u16,
    theme: &ThemePalette,
) {
    use ratatui::text::{Line, Span};

    let ring_style = if bd.utilization_percent >= 85 {
        theme.ctx_danger
    } else if bd.utilization_percent >= 70 {
        theme.ctx_warn
    } else {
        theme.ctx_ok
    };

    let bar_w = usize::from(width).saturating_sub(40).clamp(8, 24);
    let total_w = bd.context_window.max(1);
    let used_tokens = bd
        .system_prompt_tokens
        .saturating_add(bd.tools_tokens)
        .saturating_add(bd.compaction_summary_tokens)
        .saturating_add(bd.messages_tokens);
    let total_filled = if used_tokens == 0 {
        0
    } else if used_tokens >= total_w {
        bar_w
    } else {
        let scaled = u128::from(used_tokens) * (bar_w as u128) / u128::from(total_w);
        usize::try_from(scaled)
            .unwrap_or(bar_w)
            .clamp(1, bar_w.saturating_sub(1))
    };
    let [sys_c, tool_c, sum_c, msg_c] = allocate_stacked_cells(
        &[
            bd.system_prompt_tokens,
            bd.tools_tokens,
            bd.compaction_summary_tokens,
            bd.messages_tokens,
        ],
        total_filled,
    );
    let free_c = bar_w.saturating_sub(sys_c + tool_c + sum_c + msg_c);
    let [
        (sys_g, sys_st),
        (tool_g, tool_st),
        (sum_g, sum_st),
        (msg_g, msg_st),
    ] = context_segment_styles(theme);

    let mut header = vec![
        Span::styled("Context budget ", theme.bold),
        Span::styled(
            format!("{} ", context_ring_icon(bd.utilization_percent)),
            ring_style,
        ),
        Span::styled("[", theme.gauge_track),
    ];
    push_bar_segment(&mut header, sys_c, sys_g, sys_st);
    push_bar_segment(&mut header, tool_c, tool_g, tool_st);
    push_bar_segment(&mut header, sum_c, sum_g, sum_st);
    push_bar_segment(&mut header, msg_c, msg_g, msg_st);
    push_bar_segment(&mut header, free_c, "░", theme.gauge_track);
    header.push(Span::styled("]", theme.gauge_track));
    header.push(Span::styled(
        format!(
            " {}% ({} / {} · compact_at={} · {})",
            bd.utilization_percent,
            format_compact_tokens(bd.total_estimated_tokens),
            format_compact_tokens(bd.context_window),
            format_compact_tokens(bd.compaction_trigger_tokens),
            bd.estimate_source.label(),
        ),
        theme.normal,
    ));
    let cont = Span::raw("  ");
    out.extend(wrap_line(&Line::from(header), width, None, Some(&cont)));
    out.extend(wrap_line(
        &context_legend_line(bd, theme),
        width,
        None,
        Some(&cont),
    ));
    if bd.needs_compaction {
        out.push(Line::from(Span::styled(
            "  note: context at or above compaction trigger; /compact recommended",
            theme.warn,
        )));
    }
}

fn context_segment_styles(theme: &ThemePalette) -> [(&'static str, ratatui::style::Style); 4] {
    if theme.use_color {
        [
            ("█", theme.info),
            ("█", theme.card_title),
            ("▓", theme.token_cache),
            ("█", theme.token_out),
        ]
    } else {
        [
            ("█", theme.bold),
            ("▓", theme.normal),
            ("▒", theme.dim),
            ("▪", theme.normal),
        ]
    }
}

fn context_legend_line(
    bd: &ContextBreakdown,
    theme: &ThemePalette,
) -> ratatui::text::Line<'static> {
    use ratatui::text::{Line, Span};
    let [
        (sys_g, sys_st),
        (tool_g, tool_st),
        (sum_g, sum_st),
        (msg_g, msg_st),
    ] = context_segment_styles(theme);
    Line::from(vec![
        Span::styled(format!("  {sys_g} "), sys_st),
        Span::styled(
            format!(
                "system: {}  ",
                format_compact_tokens(bd.system_prompt_tokens)
            ),
            theme.dim,
        ),
        Span::styled(format!("{tool_g} "), tool_st),
        Span::styled(
            format!("tools: {}  ", format_compact_tokens(bd.tools_tokens)),
            theme.dim,
        ),
        Span::styled(format!("{sum_g} "), sum_st),
        Span::styled(
            format!(
                "summary: {}  ",
                format_compact_tokens(bd.compaction_summary_tokens)
            ),
            theme.dim,
        ),
        Span::styled(format!("{msg_g} "), msg_st),
        Span::styled(
            format!(
                "messages: {} ({} msgs / {} branch / {} dag)",
                format_compact_tokens(bd.messages_tokens),
                bd.active_message_count,
                bd.active_entry_count,
                bd.total_dag_entries
            ),
            theme.dim,
        ),
    ])
}
