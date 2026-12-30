//! `/login` 凭据配置浮窗的提供商列表与表单 Ratatui 渲染辅助。

use medal_protocol::WireProtocol;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Span;

use crate::chrome::{
    render_box_blank_row, render_box_bottom_hints, render_box_row, render_box_top,
};
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_str_to_width};

use super::{AuthOverlayState, AuthProbeStatus, AuthViewMode, FormField, ProviderFormState};

impl AuthOverlayState {
    /// 渲染 `/login` 浮窗并返回硬件光标相对位置。
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        tick_count: u64,
    ) -> Option<(u16, u16)> {
        if area.width < 18 || area.height < 4 {
            return None;
        }
        match &self.view {
            AuthViewMode::ProviderList => Some(self.render_list(area, buf, theme, tick_count)),
            AuthViewMode::Configure(form) => self.render_form(form, area, buf, theme, tick_count),
        }
    }

    fn render_list(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        tick_count: u64,
    ) -> (u16, u16) {
        let title = "Connections";
        render_box_top(area, buf, title, None, theme.rule, theme.brand);

        let inner_w = usize::from(area.width).saturating_sub(4);
        let filter_y = area.y.saturating_add(1);
        let filter_pfx = "❯ ";
        let pfx_w = display_width(filter_pfx);
        let filter_budget = inner_w.saturating_sub(pfx_w);
        let filter_txt = truncate_str_to_width(&self.filter, filter_budget);
        let display_span = if self.filter.is_empty() {
            Span::styled(
                truncate_str_to_width("Type to filter…", filter_budget),
                theme.dim,
            )
        } else {
            Span::styled(filter_txt.clone(), theme.normal)
        };
        render_box_row(
            Rect::new(area.x, filter_y, area.width, 1),
            buf,
            theme.rule,
            vec![Span::styled(filter_pfx, theme.input_focus), display_span],
        );

        let has_status_row =
            self.probe_status != AuthProbeStatus::Idle || self.status_notice.is_some();
        let reserved = 3 + u16::from(has_status_row);
        let visible_rows = usize::from(area.height.saturating_sub(reserved));
        let mut eff_scroll = self.scroll;
        if visible_rows > 0 {
            if self.selected < eff_scroll {
                eff_scroll = self.selected;
            } else if self.selected >= eff_scroll + visible_rows {
                eff_scroll = self.selected + 1 - visible_rows;
            }
        }

        for row in 0..visible_rows {
            let y = area
                .y
                .saturating_add(2)
                .saturating_add(u16::try_from(row).unwrap_or(0));
            let row_rect = Rect::new(area.x, y, area.width, 1);
            self.render_provider_row(row, eff_scroll, row_rect, inner_w, buf, theme);
        }

        if has_status_row {
            let sy = area.y.saturating_add(area.height.saturating_sub(2));
            self.render_status_line(Rect::new(area.x, sy, area.width, 1), buf, theme, tick_count);
        }

        render_box_bottom_hints(
            area,
            buf,
            &[
                ("↑/↓", "move"),
                ("Enter", "configure"),
                ("Tab", "test"),
                ("Ctrl+X", "remove"),
                ("Esc", "close"),
            ],
            theme.rule,
            theme,
        );

        let cx = area
            .x
            .saturating_add(2 + u16::try_from(pfx_w).unwrap_or(0))
            .saturating_add(u16::try_from(display_width(&filter_txt)).unwrap_or(0));
        (cx, filter_y)
    }

    fn render_provider_row(
        &self,
        row: usize,
        eff_scroll: usize,
        row_rect: Rect,
        inner_w: usize,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) {
        let Some((orig_idx, _)) = self.filtered.get(eff_scroll + row) else {
            if row == 0 && self.filtered.is_empty() {
                render_box_row(
                    row_rect,
                    buf,
                    theme.border_focus,
                    vec![Span::styled("(no matching providers)", theme.dim)],
                );
            } else {
                render_box_blank_row(row_rect, buf, theme.border_focus);
            }
            return;
        };

        let item = &self.items[*orig_idx];
        let is_sel = eff_scroll + row == self.selected;
        let row_style = if is_sel {
            theme.selection
        } else {
            theme.normal
        };
        let (icon, icon_style) = if item.is_custom_entry {
            ("+ ", theme.accent)
        } else if item.has_saved_key || item.has_env_key {
            ("● ", theme.badge_ok)
        } else {
            ("○ ", theme.dim)
        };
        let active_tag = if item.is_active { " (active)" } else { "" };
        let left = if item.is_custom_entry {
            "Custom gateway".to_owned()
        } else {
            format!("{}{}", item.provider_id, active_tag)
        };
        let sel_mark = if is_sel { "▸ " } else { "  " };
        let sel_st = if is_sel {
            theme.selection_marker
        } else {
            theme.dim
        };
        let left_budget = (inner_w / 2).max(16).min(inner_w);
        let left_clipped = truncate_str_to_width(&left, left_budget.saturating_sub(4));
        let left_w = 4 + display_width(&left_clipped);

        let mut spans = vec![
            Span::styled(sel_mark, sel_st),
            Span::styled(icon, if is_sel { theme.selection } else { icon_style }),
            Span::styled(left_clipped, row_style),
        ];

        let right_budget = inner_w.saturating_sub(left_w).saturating_sub(2);
        if right_budget > 4 {
            let status = truncate_str_to_width(&item.status_label, right_budget);
            let pad_mid = inner_w
                .saturating_sub(left_w)
                .saturating_sub(display_width(&status));
            spans.push(Span::styled(" ".repeat(pad_mid), row_style));
            spans.push(Span::styled(
                status,
                if is_sel { theme.selection } else { theme.dim },
            ));
        }
        render_box_row(row_rect, buf, theme.border_focus, spans);
    }

    fn render_form(
        &self,
        form: &ProviderFormState,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        tick_count: u64,
    ) -> Option<(u16, u16)> {
        let title = if form.is_custom {
            " Custom Gateway ".to_owned()
        } else {
            format!(" {} ", form.display_name)
        };
        render_box_top(area, buf, &title, None, theme.rule, theme.brand);
        let fields = form.fields_order();
        let status = form.form_error.is_some() || self.probe_status != AuthProbeStatus::Idle;
        let rows = area.height.saturating_sub(2 + u16::from(status)).max(1);
        let focus = fields.iter().position(|f| *f == form.focus).unwrap_or(0);
        let skip = (focus + 1).saturating_sub(usize::from(rows));
        let mut cursor = None;
        let mut y = area.y + 1;
        for &field in fields.iter().skip(skip).take(usize::from(rows)) {
            let row = Rect::new(area.x, y, area.width, 1);
            let pos = self.render_field(form, field, row, buf, theme);
            if pos.is_some() {
                cursor = pos;
            }
            y += 1;
        }
        let row = Rect::new(area.x, y, area.width, 1);
        if let Some(err) = &form.form_error {
            render_box_row(
                row,
                buf,
                theme.border_focus,
                vec![Span::styled(err.clone(), theme.error)],
            );
        } else if status {
            self.render_status_line(row, buf, theme, tick_count);
        }
        render_box_bottom_hints(
            area,
            buf,
            &[("Tab", "next"), ("Ctrl+S", "save"), ("Esc", "back")],
            theme.rule,
            theme,
        );
        cursor
    }

    fn render_field(
        &self,
        form: &ProviderFormState,
        field: FormField,
        row: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        let focused = form.focus == field;
        let suggested = self.suggested_id();
        let masked;
        let (label, value, placeholder) = match field {
            FormField::ProviderId => ("Name      ", form.provider_id.as_str(), suggested.as_str()),
            FormField::BaseUrl => (
                "Base URL  ",
                form.base_url.as_str(),
                form.placeholder_base_url.as_str(),
            ),
            FormField::ApiKey => {
                masked = if form.reveal_key {
                    form.api_key.clone()
                } else {
                    mask_live_input(&form.api_key)
                };
                let hint = if form.has_existing_saved_key {
                    "Saved · type to replace"
                } else if form.is_custom {
                    "Optional for local models"
                } else {
                    "Paste key"
                };
                ("API key   ", masked.as_str(), hint)
            }
            FormField::DefaultModel => ("Model     ", form.default_model.as_str(), "Auto-discover"),
            FormField::Protocol => {
                let name = match form.protocol {
                    WireProtocol::OpenAiChat => "OpenAI Chat",
                    WireProtocol::OpenAiResponses => "OpenAI Responses",
                    WireProtocol::AnthropicMessages => "Anthropic",
                    WireProtocol::GoogleGemini => "Google Gemini",
                    WireProtocol::AwsBedrock => "AWS Bedrock",
                    WireProtocol::GoogleVertex => "Vertex AI",
                    WireProtocol::AzureOpenAi => "Azure OpenAI",
                    WireProtocol::OllamaNative => "Ollama Native",
                };
                render_box_row(
                    row,
                    buf,
                    theme.border_focus,
                    vec![
                        Span::styled("Protocol  ", theme.dim),
                        Span::styled(
                            format!("‹ {name} ›"),
                            if focused {
                                theme.selection
                            } else {
                                theme.normal
                            },
                        ),
                    ],
                );
                return None;
            }
            FormField::ActionBar => {
                render_form_action_bar(form, row, buf, theme);
                return None;
            }
        };
        render_form_input_row(
            row,
            buf,
            theme,
            label,
            value,
            placeholder,
            focused,
            field == FormField::ApiKey,
            usize::from(row.width.saturating_sub(4)),
        )
    }

    fn render_status_line(
        &self,
        row_rect: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        tick_count: u64,
    ) {
        let span = match &self.probe_status {
            AuthProbeStatus::Probing => {
                const FRAMES: [&str; 6] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴"];
                let sp = FRAMES[usize::try_from(tick_count).unwrap_or(0) % FRAMES.len()];
                Span::styled(format!("{sp} Fetching models…"), theme.info)
            }
            AuthProbeStatus::Ok(msg) => Span::styled(format!("✓ {msg}"), theme.success),
            AuthProbeStatus::Err(msg) => Span::styled(format!("✗ {msg}"), theme.error),
            AuthProbeStatus::Idle => {
                if let Some(ref note) = self.status_notice {
                    Span::styled(note.clone(), theme.info)
                } else {
                    Span::raw("")
                }
            }
        };
        render_box_row(row_rect, buf, theme.border_focus, vec![span]);
    }
}

fn render_form_action_bar(
    form: &ProviderFormState,
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let mut btns: Vec<Span<'static>> = Vec::new();
    let labels = [
        "Save",
        "Test",
        if form.reveal_key {
            "Hide key"
        } else {
            "Show key"
        },
        "Remove",
    ];
    let count = form.action_count();
    for (idx, lbl) in labels.iter().take(count).enumerate() {
        if idx > 0 {
            btns.push(Span::raw("  "));
        }
        let style = if form.focus == FormField::ActionBar && form.action_idx == idx {
            theme.selection
        } else if idx == 0 {
            theme.accent
        } else {
            theme.normal
        };
        btns.push(Span::styled((*lbl).to_owned(), style));
    }
    render_box_row(row_rect, buf, theme.border_focus, btns);
}

#[expect(clippy::too_many_arguments, reason = "internal form row helper")]
fn render_form_input_row(
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    label: &str,
    value: &str,
    placeholder: &str,
    focused: bool,
    is_secret: bool,
    inner_w: usize,
) -> Option<(u16, u16)> {
    let label_style = if focused {
        theme.input_focus
    } else {
        theme.dim
    };
    let label_w = display_width(label);
    let val_budget = inner_w.saturating_sub(label_w);
    let (shown, val_style) = if value.is_empty() {
        (truncate_str_to_width(placeholder, val_budget), theme.dim)
    } else {
        let shown = tail_clip_to_width(value, val_budget);
        let style = if is_secret { theme.warn } else { theme.normal };
        (shown, style)
    };
    render_box_row(
        row_rect,
        buf,
        theme.border_focus,
        vec![
            Span::styled(label.to_owned(), label_style),
            Span::styled(shown.clone(), val_style),
        ],
    );
    focused.then(|| {
        let typed_w = if value.is_empty() {
            0
        } else {
            display_width(&shown)
        };
        let cx = row_rect
            .x
            .saturating_add(2)
            .saturating_add(u16::try_from(label_w + typed_w).unwrap_or(0))
            .min(row_rect.x.saturating_add(row_rect.width.saturating_sub(2)));
        (cx, row_rect.y)
    })
}

fn mask_live_input(raw: &str) -> String {
    let len = raw.chars().count();
    if len == 0 {
        return String::new();
    }
    if len <= 6 {
        return "•".repeat(len);
    }
    let tail: String = raw
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{}{tail}", "•".repeat((len - 4).min(18)))
}

fn tail_clip_to_width(text: &str, max_width: usize) -> String {
    if display_width(text) <= max_width {
        return text.to_owned();
    }
    let mut rev_chars = Vec::new();
    let mut used = 1usize;
    for ch in text.chars().rev() {
        let cw = crate::wrap::char_display_width(ch);
        if used.saturating_add(cw) > max_width {
            break;
        }
        used = used.saturating_add(cw);
        rev_chars.push(ch);
    }
    rev_chars.reverse();
    let suffix: String = rev_chars.into_iter().collect();
    format!("…{suffix}")
}
