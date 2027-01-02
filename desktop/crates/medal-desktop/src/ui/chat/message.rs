//! Bare-GPUI chat transcript item renderers: user bubbles with inline image thumbnails,
//! collapsible thinking cards, assistant Markdown prose, compaction dividers, notices, and turn
//! metadata footers.

use std::sync::{Arc, OnceLock};

use gpui::{
    AnyElement, App, Div, ElementId, Entity, FontWeight, Image, ImageFormat,
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, TextRun, Window, div, font,
    img, px, relative,
};
use medal_protocol::{StopReason, TokenUsage};
use time::{OffsetDateTime, UtcOffset};

use crate::state::types::UserAttachmentChip;
use crate::theme::MedalTheme;
use crate::ui::chat::tool_card::{format_bytes_u64, format_duration_ms};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::markdown::{
    ParsedMarkdown, SelectableText, render_markdown_blocks, render_parsed_markdown,
    render_selectable_plain_text,
};
use crate::ui::primitives::pulse::{PulseCaret, PulseDot};
use crate::ui::primitives::{BadgeTone, chrome};

/// Maximum reading column width inside the centered virtualized chat stage (`860px`).
pub const READING_COLUMN_MAX_WIDTH: f32 = 860.0;

/// Maximum bubble width for right-aligned user prompts inside the reading column.
const USER_BUBBLE_MAX_WIDTH: f32 = 680.0;

/// Maximum thinking lines rendered inside an expanded thinking card before showing a cap hint.
const MAX_EXPANDED_THINKING_LINES: usize = 400;

/// Click handler signature used by interactive message controls.
pub type MessageCallback = Box<dyn Fn(&mut Window, &mut App) + 'static>;

/// Wrap a transcript row element inside the centered `860px` reading column with generous side
/// margins (including clearance for the `22px` right-edge turn rail / scrollbar) for comfortable
/// reading on all window widths.
pub fn reading_column(child: AnyElement) -> AnyElement {
    div()
        .w_full()
        .flex()
        .justify_center()
        .pl(px(24.0))
        .pr(px(30.0))
        .child(
            div()
                .w_full()
                .max_w(px(READING_COLUMN_MAX_WIDTH))
                .child(child),
        )
        .into_any_element()
}

/// Detect a supported [`gpui::ImageFormat`] from raw encoded image magic bytes.
///
/// Used alongside MIME inspection so corrupted or non-image payloads gracefully render as file
/// chips instead of attempting doomed decodes.
pub fn detect_image_format_from_bytes(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(ImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some(ImageFormat::Gif);
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::Webp);
    }
    if bytes.len() >= 2 && bytes.starts_with(b"BM") {
        return Some(ImageFormat::Bmp);
    }
    if bytes.len() >= 4 && (bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*")) {
        return Some(ImageFormat::Tiff);
    }
    if let Ok(head) = std::str::from_utf8(&bytes[..bytes.len().min(256)]) {
        let trimmed = head.trim_start();
        if trimmed.starts_with("<svg") || (trimmed.starts_with("<?xml") && trimmed.contains("<svg"))
        {
            return Some(ImageFormat::Svg);
        }
    }
    None
}

/// Attempt to build a cached GPUI [`Image`] from a [`UserAttachmentChip`]'s preview bytes.
///
/// Validates magic bytes first so corrupted or synthetic placeholder byte slices safely return
/// `None` and fall back to an attachment chip.
pub fn try_build_thumbnail_image(chip: &UserAttachmentChip) -> Option<Arc<Image>> {
    if !chip.is_image {
        return None;
    }
    let bytes = chip.preview_bytes.as_ref()?;
    if bytes.is_empty() {
        return None;
    }
    let detected = detect_image_format_from_bytes(bytes)?;
    let declared = ImageFormat::from_mime_type(&chip.media_type.to_ascii_lowercase());
    let format = match declared {
        Some(fmt) if fmt == detected => fmt,
        _ => detected,
    };
    Some(Arc::new(Image::from_bytes(format, bytes.as_ref().clone())))
}

/// Format a token count compactly (`842`, `12.4k`, `1.5M`).
pub fn format_token_count(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    if tokens < 1_000_000 {
        let tenths = tokens / 100;
        return format!("{}.{}k", tenths / 10, tenths % 10);
    }
    let tenths = tokens / 100_000;
    format!("{}.{}M", tenths / 10, tenths % 10)
}

/// Compute prompt-cache hit percentage (`0..=100`) when cache reads are present.
pub fn format_cache_hit_pct(usage: TokenUsage) -> Option<u8> {
    let total_input = usage.total_input_tokens();
    if total_input == 0 || usage.cache_read_tokens == 0 {
        return None;
    }
    let pct = (u128::from(usage.cache_read_tokens).saturating_mul(100))
        .checked_div(u128::from(total_input))?
        .min(100);
    u8::try_from(pct).ok()
}

/// Format an estimated USD cost cleanly (`<$0.001`, `$0.0042`, `$0.032`, `$1.42`).
pub fn format_cost_usd(cost: f64) -> Option<String> {
    if !cost.is_finite() || cost <= 0.0 {
        return None;
    }
    if cost < 0.0005 {
        return Some("<$0.001".to_owned());
    }
    if cost < 0.01 {
        return Some(format!("${cost:.4}"));
    }
    if cost < 1.0 {
        return Some(format!("${cost:.3}"));
    }
    Some(format!("${cost:.2}"))
}

/// Parsed RFC 8536 `TZif` local timezone transition table (zero `unsafe`, zero subprocesses).
#[derive(Debug, Clone, PartialEq, Eq)]
struct TzifTable {
    transitions: Vec<i64>,
    type_indices: Vec<u8>,
    utc_offsets: Vec<i32>,
    default_offset: i32,
}

impl TzifTable {
    fn offset_for_unix_secs(&self, unix_secs: i64) -> UtcOffset {
        let secs = if self.transitions.is_empty() {
            self.default_offset
        } else {
            let idx = self.transitions.partition_point(|&t| t <= unix_secs);
            if idx == 0 {
                self.default_offset
            } else {
                self.type_indices
                    .get(idx - 1)
                    .and_then(|&ti| self.utc_offsets.get(usize::from(ti)).copied())
                    .unwrap_or(self.default_offset)
            }
        };
        UtcOffset::from_whole_seconds(secs).unwrap_or(UtcOffset::UTC)
    }
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_be_i32(bytes: &[u8], offset: usize) -> Option<i32> {
    let slice: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(i32::from_be_bytes(slice))
}

fn read_be_i64(bytes: &[u8], offset: usize) -> Option<i64> {
    let slice: [u8; 8] = bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?;
    Some(i64::from_be_bytes(slice))
}

/// Parse an RFC 8536 `TZif` v1/v2/v3 binary timezone file into transition lookup tables.
fn parse_tzif(bytes: &[u8]) -> Option<TzifTable> {
    if bytes.get(0..4) != Some(b"TZif") || bytes.len() < 44 {
        return None;
    }
    let version = *bytes.get(4)?;
    let (block_offset, is_v2) = if matches!(version, b'2' | b'3' | b'4') {
        let isutcnt = usize::try_from(read_be_u32(bytes, 20)?).ok()?;
        let isstdcnt = usize::try_from(read_be_u32(bytes, 24)?).ok()?;
        let leapcnt = usize::try_from(read_be_u32(bytes, 28)?).ok()?;
        let timecnt = usize::try_from(read_be_u32(bytes, 32)?).ok()?;
        let typecnt = usize::try_from(read_be_u32(bytes, 36)?).ok()?;
        let charcnt = usize::try_from(read_be_u32(bytes, 40)?).ok()?;
        let v1_body = timecnt
            .checked_mul(5)?
            .checked_add(typecnt.checked_mul(6)?)?
            .checked_add(charcnt)?
            .checked_add(leapcnt.checked_mul(8)?)?
            .checked_add(isstdcnt)?
            .checked_add(isutcnt)?;
        let v2_hdr = 44usize.checked_add(v1_body)?;
        if bytes.get(v2_hdr..v2_hdr.checked_add(4)?) != Some(b"TZif") {
            return None;
        }
        (v2_hdr, true)
    } else {
        (0, false)
    };

    let timecnt = usize::try_from(read_be_u32(bytes, block_offset.checked_add(32)?)?).ok()?;
    let typecnt = usize::try_from(read_be_u32(bytes, block_offset.checked_add(36)?)?).ok()?;
    if typecnt == 0 {
        return None;
    }

    let time_width = if is_v2 { 8usize } else { 4usize };
    let times_start = block_offset.checked_add(44)?;
    let indices_start = times_start.checked_add(timecnt.checked_mul(time_width)?)?;
    let types_start = indices_start.checked_add(timecnt)?;
    let types_end = types_start.checked_add(typecnt.checked_mul(6)?)?;
    if types_end > bytes.len() {
        return None;
    }

    let mut transitions = Vec::with_capacity(timecnt);
    for i in 0..timecnt {
        let pos = times_start.checked_add(i.checked_mul(time_width)?)?;
        let ts = if is_v2 {
            read_be_i64(bytes, pos)?
        } else {
            i64::from(read_be_i32(bytes, pos)?)
        };
        transitions.push(ts);
    }

    let type_indices = bytes.get(indices_start..types_start)?.to_vec();
    let mut utc_offsets = Vec::with_capacity(typecnt);
    let mut first_std_offset = None;
    for i in 0..typecnt {
        let pos = types_start.checked_add(i.checked_mul(6)?)?;
        let utoff = read_be_i32(bytes, pos)?;
        let is_dst = *bytes.get(pos.checked_add(4)?)? != 0;
        if !is_dst && first_std_offset.is_none() {
            first_std_offset = Some(utoff);
        }
        utc_offsets.push(utoff);
    }
    let default_offset = first_std_offset.or_else(|| utc_offsets.first().copied())?;

    Some(TzifTable {
        transitions,
        type_indices,
        utc_offsets,
        default_offset,
    })
}

fn load_system_tzif() -> Option<TzifTable> {
    if let Ok(tz) = std::env::var("TZ") {
        let trimmed = tz.trim();
        if trimmed.eq_ignore_ascii_case("UTC")
            || trimmed.eq_ignore_ascii_case("GMT")
            || trimmed == "UTC0"
            || trimmed == "GMT0"
        {
            return Some(TzifTable {
                transitions: Vec::new(),
                type_indices: Vec::new(),
                utc_offsets: vec![0],
                default_offset: 0,
            });
        }
        let rel = trimmed.strip_prefix(':').unwrap_or(trimmed);
        if !rel.is_empty() {
            let candidates = [
                std::path::PathBuf::from(rel),
                std::path::PathBuf::from("/var/db/timezone/zoneinfo").join(rel),
                std::path::PathBuf::from("/usr/share/zoneinfo").join(rel),
            ];
            for path in candidates {
                if let Ok(bytes) = std::fs::read(&path)
                    && let Some(table) = parse_tzif(&bytes)
                {
                    return Some(table);
                }
            }
        }
    }
    let bytes = std::fs::read("/etc/localtime").ok()?;
    parse_tzif(&bytes)
}

/// Resolve the local system [`UtcOffset`] in effect at `unix_secs` without `unsafe` or spawning
/// subprocesses (reads `/etc/localtime` `TZif` once and caches it process-wide, falling back to UTC).
pub fn local_utc_offset_for_unix_secs(unix_secs: i64) -> UtcOffset {
    static LOCAL_TZ: OnceLock<Option<TzifTable>> = OnceLock::new();
    LOCAL_TZ
        .get_or_init(load_system_tzif)
        .as_ref()
        .map_or(UtcOffset::UTC, |tz| tz.offset_for_unix_secs(unix_secs))
}

/// Format a millisecond Unix timestamp as `HH:MM` in an explicit [`UtcOffset`].
pub fn format_timestamp_hm_with_offset(timestamp_ms: i64, offset: UtcOffset) -> Option<String> {
    if timestamp_ms <= 0 {
        return None;
    }
    let secs = timestamp_ms / 1_000;
    let dt = OffsetDateTime::from_unix_timestamp(secs)
        .ok()?
        .to_offset(offset);
    Some(format!("{:02}:{:02}", dt.hour(), dt.minute()))
}

/// Format a Unix millisecond timestamp as local system `HH:MM` when valid and positive.
pub fn format_timestamp_hm(timestamp_ms: i64) -> Option<String> {
    if timestamp_ms <= 0 {
        return None;
    }
    let offset = local_utc_offset_for_unix_secs(timestamp_ms / 1_000);
    format_timestamp_hm_with_offset(timestamp_ms, offset)
}

/// Format the collapsible header summary for a thinking block (`Thinking · 12 lines · 1.4s`).
pub fn format_thinking_header(
    text: &str,
    redacted: bool,
    duration_ms: Option<u64>,
    is_streaming: bool,
) -> String {
    if redacted {
        return "Thinking · redacted by provider".to_owned();
    }
    let line_count = text.lines().count().max(usize::from(!text.is_empty()));
    let mut parts = Vec::with_capacity(3);
    parts.push(if is_streaming {
        "Thinking…".to_owned()
    } else {
        "Thinking".to_owned()
    });
    if line_count > 0 {
        let noun = if line_count == 1 { "line" } else { "lines" };
        parts.push(format!("{line_count} {noun}"));
    }
    if let Some(ms) = duration_ms.filter(|&ms| ms >= 100) {
        parts.push(format_duration_ms(ms));
    }
    parts.join(" · ")
}

/// Render a user message bubble with right-aligned hierarchy, inline image thumbnails via GPUI
/// `img(...)`, and file/PDF attachment chips.
pub fn render_user_message(
    id: u64,
    text: &str,
    attachments: &[UserAttachmentChip],
    thumbnails: &[Option<Arc<Image>>],
    actions: AnyElement,
    timestamp_ms: i64,
    theme: &MedalTheme,
) -> AnyElement {
    let group_name = SharedString::from(format!("user-msg-{id}"));

    let mut bubble = div()
        .max_w(px(USER_BUBBLE_MAX_WIDTH))
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .px(px(15.0))
        .py(px(11.0))
        .rounded(px(14.0))
        .rounded_br(px(4.0))
        .bg(theme.bg_user_bubble)
        .border_1()
        .border_color(theme.border);

    if !attachments.is_empty() {
        let mut attach_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_start()
            .gap(px(8.0));

        for (idx, chip) in attachments.iter().enumerate() {
            let cached_img = thumbnails.get(idx).and_then(Clone::clone);
            attach_row = attach_row.child(render_attachment_item(id, idx, chip, cached_img, theme));
        }
        bubble = bubble.child(attach_row);
    }

    if !text.trim().is_empty() {
        bubble = bubble.child(render_selectable_plain_text(
            ("user-msg-text", id),
            text,
            false,
            theme,
        ));
    }

    let mut stack = div()
        .w_full()
        .group(group_name.clone())
        .pt(px(10.0))
        .pb(px(8.0))
        .flex()
        .flex_col()
        .items_end()
        .gap(px(3.0))
        .child(bubble);

    stack = stack.child(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .text_size(px(11.))
            .text_color(theme.text_muted)
            .opacity(0.)
            .group_hover(group_name, |s| s.opacity(1.))
            .children(format_timestamp_hm(timestamp_ms))
            .child(actions),
    );

    reading_column(stack.into_any_element())
}

fn render_attachment_item(
    msg_id: u64,
    idx: usize,
    chip: &UserAttachmentChip,
    cached_img: Option<Arc<Image>>,
    theme: &MedalTheme,
) -> AnyElement {
    if let Some(image_data) = cached_img {
        let fallback_label = chip.label.clone();
        let fallback_mime = chip.media_type.clone();
        let fallback_bytes = chip.byte_len;
        let fallback_theme = *theme;
        let caption_size = format_bytes_u64(u64::try_from(chip.byte_len).unwrap_or(0));

        return div()
            .flex()
            .flex_col()
            .w(px(148.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_elevated)
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(
                img(image_data)
                    .id(ElementId::Name(SharedString::from(format!(
                        "user-img-{msg_id}-{idx}"
                    ))))
                    .w(px(148.0))
                    .h(px(96.0))
                    .object_fit(ObjectFit::Cover)
                    .with_loading(move || {
                        div()
                            .w(px(148.0))
                            .h(px(96.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(fallback_theme.bg_code)
                            .text_size(MedalTheme::text_xs())
                            .text_color(fallback_theme.text_muted)
                            .child("Loading…")
                            .into_any_element()
                    })
                    .with_fallback(move || {
                        render_attachment_chip_card(
                            &fallback_label,
                            &fallback_mime,
                            fallback_bytes,
                            true,
                            &fallback_theme,
                        )
                        .into_any_element()
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .px(px(7.0))
                    .py(px(4.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_secondary)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(SharedString::from(chip.label.clone())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(MedalTheme::mono_font())
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child(SharedString::from(caption_size)),
                    ),
            )
            .into_any_element();
    }

    render_attachment_chip_card(
        &chip.label,
        &chip.media_type,
        chip.byte_len,
        chip.is_image,
        theme,
    )
    .into_any_element()
}

fn render_attachment_chip_card(
    label: &str,
    media_type: &str,
    byte_len: usize,
    is_image: bool,
    theme: &MedalTheme,
) -> Div {
    let (kind_label, kind_tone) = attachment_kind_badge(media_type, is_image);
    let mut chip_div = div()
        .max_w(px(260.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(8.0))
        .py(px(5.0))
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border)
        .child(chrome::badge(kind_label, kind_tone, theme))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_primary)
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(label.to_owned())),
        );

    if byte_len > 0 {
        let size_text = format_bytes_u64(u64::try_from(byte_len).unwrap_or(0));
        chip_div = chip_div.child(
            div()
                .flex_shrink_0()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(size_text)),
        );
    }

    chip_div
}

fn attachment_kind_badge(media_type: &str, is_image: bool) -> (&'static str, BadgeTone) {
    if is_image {
        return ("IMG", BadgeTone::Info);
    }
    match media_type.to_ascii_lowercase().as_str() {
        "application/pdf" => ("PDF", BadgeTone::Accent),
        "application/x-ipynb+json" => ("IPYNB", BadgeTone::Warning),
        "text/markdown" => ("MD", BadgeTone::Neutral),
        "application/json" => ("JSON", BadgeTone::Neutral),
        _ => ("FILE", BadgeTone::Neutral),
    }
}

/// Render a committed collapsible `AssistantThinking` disclosure card.
#[allow(clippy::too_many_arguments)]
pub fn render_thinking_card(
    id: u64,
    text: &str,
    redacted: bool,
    collapsed: bool,
    duration_ms: Option<u64>,
    theme: &MedalTheme,
    on_toggle: Option<MessageCallback>,
    cx: &App,
) -> AnyElement {
    render_thinking_card_inner(
        ElementId::from(("thinking-card", id)),
        id,
        text,
        redacted,
        collapsed,
        duration_ms,
        false,
        None,
        theme,
        on_toggle,
        cx,
    )
}

/// Render a live streaming thinking disclosure card with an isolated [`PulseDot`] indicator.
pub fn render_streaming_thinking_card(
    text: &str,
    expanded: bool,
    elapsed_ms: Option<u64>,
    pulse_dot: Option<Entity<PulseDot>>,
    theme: &MedalTheme,
    on_toggle: Option<MessageCallback>,
    cx: &App,
) -> AnyElement {
    render_thinking_card_inner(
        ElementId::Name(SharedString::new_static("streaming-thinking-card")),
        u64::MAX - 1,
        text,
        false,
        !expanded,
        elapsed_ms,
        true,
        pulse_dot,
        theme,
        on_toggle,
        cx,
    )
}

fn render_thinking_indicator(
    redacted: bool,
    is_streaming: bool,
    pulse_dot: Option<Entity<PulseDot>>,
    theme: &MedalTheme,
) -> AnyElement {
    if is_streaming {
        if let Some(dot) = pulse_dot {
            return dot.into_any_element();
        }
        return chrome::status_dot(BadgeTone::Accent, theme).into_any_element();
    }
    if redacted {
        return icons::icon_xs(IconName::Lock, theme.text_muted).into_any_element();
    }
    icons::icon_xs(IconName::Sparkles, theme.accent.opacity(0.85)).into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_thinking_card_inner(
    root_id: ElementId,
    numeric_id: u64,
    text: &str,
    redacted: bool,
    collapsed: bool,
    duration_ms: Option<u64>,
    is_streaming: bool,
    pulse_dot: Option<Entity<PulseDot>>,
    theme: &MedalTheme,
    on_toggle: Option<MessageCallback>,
    cx: &App,
) -> AnyElement {
    let header_label = format_thinking_header(text, redacted, duration_ms, is_streaming);
    let hover_bg = theme.bg_surface_hover;
    let active_bg = theme.bg_surface_active;
    let indicator = render_thinking_indicator(redacted, is_streaming, pulse_dot, theme);

    let mut header = div()
        .id(("thinking-hdr", numeric_id))
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(MedalTheme::space_3())
        .py(px(7.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(indicator)
                .child(
                    div()
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_streaming {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        })
                        .child(SharedString::from(header_label)),
                ),
        );

    if !redacted {
        let chevron = if collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };
        header = header
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .child(icons::icon_xs(chevron, theme.text_muted));
        if let Some(toggle_cb) = on_toggle {
            header = header.on_click(move |_event, window, cx| {
                toggle_cb(window, cx);
            });
        }
    }

    let border_color = if is_streaming {
        theme.accent_border
    } else {
        theme.border_subtle
    };

    let mut card = div()
        .id(root_id)
        .w_full()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_sidebar.opacity(0.75))
        .border_1()
        .border_color(border_color)
        .overflow_hidden()
        .child(header);

    if !collapsed && !redacted && !text.trim().is_empty() {
        card = card.child(render_thinking_body(numeric_id, text, theme, cx));
    }

    reading_column(div().w_full().py(px(4.0)).child(card).into_any_element())
}

fn render_thinking_body(numeric_id: u64, text: &str, theme: &MedalTheme, cx: &App) -> AnyElement {
    let mono_font = font(MedalTheme::mono_font());
    let total_lines = text.lines().count();
    let hidden_lines = total_lines.saturating_sub(MAX_EXPANDED_THINKING_LINES);

    let mut joined = String::with_capacity(text.len().min(32 * 1024));
    for (idx, raw_line) in text.lines().take(MAX_EXPANDED_THINKING_LINES).enumerate() {
        if idx > 0 {
            joined.push('\n');
        }
        let clean = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if clean.contains('\t') {
            joined.push_str(&clean.replace('\t', "    "));
        } else {
            joined.push_str(clean);
        }
    }

    let mut lines_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs())
        .line_height(relative(1.5))
        .text_color(theme.text_secondary);

    if !joined.is_empty() {
        let run = TextRun {
            len: joined.len(),
            font: mono_font,
            color: theme.text_secondary,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        lines_col = lines_col.child(SelectableText::new(
            ("thinking-body-sel", numeric_id),
            SharedString::from(joined),
            vec![run],
            theme.selection_bg,
        ));
    }

    if hidden_lines > 0 {
        let noun = if hidden_lines == 1 { "line" } else { "lines" };
        lines_col = lines_col.child(
            div()
                .pt(px(6.0))
                .font_family(MedalTheme::ui_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(format!("… +{hidden_lines} {noun}"))),
        );
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .px(MedalTheme::space_3())
        .py(px(10.0))
        .bg(theme.bg_code.opacity(0.65))
        .border_t_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(2.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(theme.accent.opacity(0.45)),
                )
                .child(lines_col),
        )
        .child(
            div()
                .w_full()
                .flex()
                .justify_end()
                .child(chrome::copy_button_with_feedback(
                    ("copy-thinking", numeric_id),
                    "Copy",
                    text.to_owned(),
                    theme,
                    cx,
                )),
        )
        .into_any_element()
}

/// Render a committed `AssistantText` item via cached `render_markdown_blocks` with a subtle
/// hover-accented copy button showing transient `"Copied"` feedback.
pub fn render_assistant_text(id: u64, markdown: &str, theme: &MedalTheme, cx: &App) -> AnyElement {
    let rendered_md = render_markdown_blocks(("assistant-md", id), markdown, theme);
    render_assistant_text_shell(id, markdown, rendered_md, false, None, theme, cx)
}

/// Render the live streaming `StreamingDraft::text` from a pre-parsed [`ParsedMarkdown`] with an
/// isolated [`PulseCaret`].
pub fn render_streaming_assistant_text(
    parsed: &ParsedMarkdown,
    markdown: &str,
    pulse_caret: Option<Entity<PulseCaret>>,
    theme: &MedalTheme,
    cx: &App,
) -> AnyElement {
    let id = u64::MAX - 2;
    let rendered_md = render_parsed_markdown(("assistant-md", id), parsed, theme, None);
    render_assistant_text_shell(id, markdown, rendered_md, true, pulse_caret, theme, cx)
}

fn render_assistant_text_shell(
    id: u64,
    markdown: &str,
    rendered_md: AnyElement,
    is_streaming: bool,
    pulse_caret: Option<Entity<PulseCaret>>,
    theme: &MedalTheme,
    cx: &App,
) -> AnyElement {
    let group_name = SharedString::from(format!("assistant-msg-{id}"));

    let mut header_left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(icons::icon_xs(IconName::Sparkles, theme.accent))
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_secondary)
                .child("Medal"),
        );

    if is_streaming {
        header_left = header_left.child(chrome::badge("Streaming", BadgeTone::Accent, theme));
    }

    let copy_btn =
        chrome::copy_button_with_feedback(("copy-md", id), "", markdown.to_owned(), theme, cx)
            .opacity(0.0)
            .group_hover(group_name.clone(), |s| s.opacity(1.0));

    let header = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .mb(px(6.0))
        .child(header_left)
        .child(copy_btn);

    let mut body = div()
        .w_full()
        .group(group_name)
        .pt(px(8.0))
        .pb(px(8.0))
        .flex()
        .flex_col()
        .child(header)
        .child(rendered_md);

    if is_streaming {
        let caret_el = pulse_caret.map_or_else(
            || {
                div()
                    .w(px(7.0))
                    .h(px(14.0))
                    .rounded(px(2.0))
                    .bg(theme.accent)
                    .into_any_element()
            },
            IntoElement::into_any_element,
        );
        body = body.child(
            div()
                .pt(px(4.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(caret_el),
        );
    }

    reading_column(body.into_any_element())
}

/// Render a subtle pulsing indicator while a turn is busy waiting for the model's first token.
pub fn render_streaming_idle_pulse(
    elapsed_ms: Option<u64>,
    pulse_dot: Option<Entity<PulseDot>>,
    theme: &MedalTheme,
) -> AnyElement {
    let label = match elapsed_ms.filter(|&ms| ms >= 1_000) {
        Some(ms) => format!("Thinking · {}", format_duration_ms(ms)),
        None => "Thinking…".to_owned(),
    };
    let dot_el = pulse_dot.map_or_else(
        || chrome::status_dot(BadgeTone::Accent, theme).into_any_element(),
        IntoElement::into_any_element,
    );

    reading_column(
        div()
            .w_full()
            .py(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(dot_el)
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_muted)
                    .child(SharedString::from(label)),
            )
            .into_any_element(),
    )
}

/// Render a transient step-retry / backoff banner inside the streaming tail.
pub fn render_retry_banner(text: &str, theme: &MedalTheme) -> AnyElement {
    reading_column(
        div()
            .w_full()
            .py(px(4.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(MedalTheme::space_3())
                    .py(px(7.0))
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.warning_subtle)
                    .border_1()
                    .border_color(theme.warning.opacity(0.4))
                    .child(icons::icon_sm(IconName::AlertTriangle, theme.warning))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.warning)
                            .child(SharedString::from(text.to_owned())),
                    ),
            )
            .into_any_element(),
    )
}

/// Render a centered horizontal rule with a pill badge for a context compaction checkpoint.
pub fn render_compaction_divider(
    estimated_tokens: u64,
    summary_preview: Option<&str>,
    theme: &MedalTheme,
) -> AnyElement {
    let token_label = format_token_count(estimated_tokens);
    let pill_label = format!("Compacted · ~{token_label} tokens");

    let mut stack = div()
        .w_full()
        .py(px(12.0))
        .flex()
        .flex_col()
        .items_center()
        .gap(px(6.0))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(div().flex_1().h(px(1.0)).bg(theme.border_subtle))
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(12.0))
                        .py(px(3.0))
                        .rounded_full()
                        .bg(theme.bg_elevated)
                        .border_1()
                        .border_color(theme.border)
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_secondary)
                        .child(icons::icon_xs(IconName::Layers, theme.text_muted))
                        .child(SharedString::from(pill_label)),
                )
                .child(div().flex_1().h(px(1.0)).bg(theme.border_subtle)),
        );

    if let Some(preview) = summary_preview.map(str::trim).filter(|s| !s.is_empty()) {
        stack = stack.child(
            div()
                .max_w(px(620.0))
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(preview.to_owned())),
        );
    }

    reading_column(stack.into_any_element())
}

/// Render a clean muted inline status pill (or danger-tinted callout when `is_error`).
pub fn render_system_notice(
    id: u64,
    text: &str,
    is_error: bool,
    theme: &MedalTheme,
    on_retry: Option<MessageCallback>,
) -> AnyElement {
    let (bg, border, fg, icon_name, icon_color) = if is_error {
        (
            theme.danger_subtle,
            theme.danger.opacity(0.4),
            theme.danger,
            IconName::AlertTriangle,
            theme.danger,
        )
    } else {
        (
            theme.bg_sidebar,
            theme.border_subtle,
            theme.text_secondary,
            IconName::Info,
            theme.text_muted,
        )
    };

    let mut pill = div()
        .max_w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(5.0))
        .rounded(if is_error {
            MedalTheme::radius_md()
        } else {
            px(9999.0)
        })
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(icons::icon_xs(icon_name, icon_color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(MedalTheme::text_xs())
                .text_color(fg)
                .child(SharedString::from(text.to_owned())),
        );

    if is_error && let Some(retry_cb) = on_retry {
        pill = pill.child(render_retry_ghost_button(
            ("notice-retry", id),
            theme,
            retry_cb,
        ));
    }

    reading_column(
        div()
            .w_full()
            .py(px(5.0))
            .flex()
            .justify_center()
            .child(pill)
            .into_any_element(),
    )
}

/// Render the crisp per-turn metadata footer strip (duration, tokens, cache hit %, USD cost).
pub fn render_turn_footer(
    id: u64,
    usage: TokenUsage,
    stop_reason: StopReason,
    duration_ms: Option<u64>,
    estimated_cost_usd: Option<f64>,
    theme: &MedalTheme,
    on_retry: Option<MessageCallback>,
) -> AnyElement {
    let mut meta_parts: Vec<String> = Vec::with_capacity(4);
    if let Some(ms) = duration_ms {
        meta_parts.push(format_duration_ms(ms));
    }
    if !usage.is_empty() {
        let in_tok = format_token_count(usage.total_input_tokens());
        let out_tok = format_token_count(usage.output_tokens);
        meta_parts.push(format!("{in_tok} in · {out_tok} out"));
    }
    if let Some(pct) = format_cache_hit_pct(usage) {
        meta_parts.push(format!("{pct}% cache"));
    }
    if let Some(cost_str) = estimated_cost_usd.and_then(format_cost_usd) {
        meta_parts.push(cost_str);
    }

    let stop_badge = stop_reason_badge(stop_reason);
    let can_retry = matches!(
        stop_reason,
        StopReason::Failed | StopReason::Cancelled | StopReason::MaxSteps
    );

    let mut left = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0));

    if let Some((label, tone)) = stop_badge {
        left = left.child(chrome::badge(label, tone, theme));
    }

    if !meta_parts.is_empty() {
        left = left.child(
            div()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(meta_parts.join("  ·  "))),
        );
    }

    let mut row = div()
        .w_full()
        .pt(px(4.0))
        .pb(px(14.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .border_b_1()
        .border_color(theme.border_subtle.opacity(0.6))
        .child(left);

    if can_retry && let Some(retry_cb) = on_retry {
        row = row.child(render_retry_ghost_button(
            ("turn-retry", id),
            theme,
            retry_cb,
        ));
    }

    reading_column(row.into_any_element())
}

fn render_retry_ghost_button(
    id: impl Into<ElementId>,
    theme: &MedalTheme,
    on_retry: MessageCallback,
) -> impl IntoElement {
    let hover_bg = theme.bg_surface_hover;
    let active_bg = theme.bg_surface_active;
    let hover_text = theme.text_primary;
    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(8.0))
        .rounded(MedalTheme::radius_sm())
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.text_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_text))
        .active(move |s| s.bg(active_bg))
        .on_click(move |_event, window, cx| {
            on_retry(window, cx);
        })
        .child(icons::icon_xs(IconName::RotateCcw, theme.text_secondary))
        .child("Retry")
}

fn stop_reason_badge(reason: StopReason) -> Option<(&'static str, BadgeTone)> {
    match reason {
        StopReason::MaxTokens => Some(("Max tokens", BadgeTone::Warning)),
        StopReason::MaxSteps => Some(("Max steps", BadgeTone::Warning)),
        StopReason::PauseTurn => Some(("Paused", BadgeTone::Info)),
        StopReason::Refusal => Some(("Refused", BadgeTone::Danger)),
        StopReason::Failed => Some(("Failed", BadgeTone::Danger)),
        StopReason::Cancelled => Some(("Cancelled", BadgeTone::Warning)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_tokens_cache_hit_and_usd_costs() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(842), "842");
        assert_eq!(format_token_count(1_000), "1.0k");
        assert_eq!(format_token_count(12_450), "12.4k");
        assert_eq!(format_token_count(1_540_000), "1.5M");

        let usage = TokenUsage {
            input_tokens: 200,
            output_tokens: 150,
            cache_read_tokens: 800,
            cache_write_tokens: 0,
        };
        assert_eq!(format_cache_hit_pct(usage), Some(80));
        assert_eq!(format_cache_hit_pct(TokenUsage::default()), None);

        assert_eq!(format_cost_usd(0.0), None);
        assert_eq!(format_cost_usd(f64::NAN), None);
        assert_eq!(format_cost_usd(0.0001).as_deref(), Some("<$0.001"));
        assert_eq!(format_cost_usd(0.0042).as_deref(), Some("$0.0042"));
        assert_eq!(format_cost_usd(0.032).as_deref(), Some("$0.032"));
        assert_eq!(format_cost_usd(1.425).as_deref(), Some("$1.43"));
    }

    #[test]
    fn detects_valid_image_magic_bytes_and_rejects_corrupted_bytes() {
        let png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        assert_eq!(detect_image_format_from_bytes(&png), Some(ImageFormat::Png));

        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0];
        assert_eq!(
            detect_image_format_from_bytes(&jpeg),
            Some(ImageFormat::Jpeg)
        );

        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        assert_eq!(
            detect_image_format_from_bytes(webp),
            Some(ImageFormat::Webp)
        );

        let gif = b"GIF89a\x01\x00";
        assert_eq!(detect_image_format_from_bytes(gif), Some(ImageFormat::Gif));

        let garbage = [1_u8, 2, 3, 4];
        assert_eq!(detect_image_format_from_bytes(&garbage), None);

        let bad_chip = UserAttachmentChip {
            label: "corrupt.png".to_owned(),
            media_type: "image/png".to_owned(),
            byte_len: garbage.len(),
            is_image: true,
            preview_bytes: Some(Arc::new(garbage.to_vec())),
        };
        assert!(try_build_thumbnail_image(&bad_chip).is_none());

        let good_chip = UserAttachmentChip {
            label: "ok.png".to_owned(),
            media_type: "image/png".to_owned(),
            byte_len: png.len(),
            is_image: true,
            preview_bytes: Some(Arc::new(png.to_vec())),
        };
        assert!(try_build_thumbnail_image(&good_chip).is_some());
    }

    #[test]
    fn formats_thinking_header_variants_and_timestamps() {
        assert_eq!(
            format_thinking_header("line 1\nline 2", false, Some(1_400), false),
            "Thinking · 2 lines · 1.4s"
        );
        assert_eq!(
            format_thinking_header("single line", false, None, true),
            "Thinking… · 1 line"
        );
        assert_eq!(
            format_thinking_header("", true, None, false),
            "Thinking · redacted by provider"
        );
        assert_eq!(format_timestamp_hm(0), None);
        assert_eq!(
            format_timestamp_hm_with_offset(1_700_000_000_000, UtcOffset::UTC).as_deref(),
            Some("22:13")
        );
        let plus_8 = UtcOffset::from_hms(8, 0, 0).expect("valid +08:00 offset");
        assert_eq!(
            format_timestamp_hm_with_offset(1_700_000_000_000, plus_8).as_deref(),
            Some("06:13")
        );
        let minus_7 = UtcOffset::from_hms(-7, 0, 0).expect("valid -07:00 offset");
        assert_eq!(
            format_timestamp_hm_with_offset(1_700_000_000_000, minus_7).as_deref(),
            Some("15:13")
        );
        assert_eq!(
            format_timestamp_hm(1_700_000_000_000),
            format_timestamp_hm_with_offset(
                1_700_000_000_000,
                local_utc_offset_for_unix_secs(1_700_000_000)
            )
        );
    }

    #[test]
    fn parses_tzif_v1_and_v2_transitions_accurately() {
        // Synthetic TZif v2 buffer with 2 transitions: -08:00 (PST) -> -07:00 (PDT) at t=1_000.
        let mut buf = Vec::new();
        // v1 header (0 transitions, 1 type)
        buf.extend_from_slice(b"TZif2");
        buf.extend_from_slice(&[0u8; 15]);
        buf.extend_from_slice(&0u32.to_be_bytes()); // isutcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // isstdcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // leapcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // timecnt
        buf.extend_from_slice(&1u32.to_be_bytes()); // typecnt
        buf.extend_from_slice(&4u32.to_be_bytes()); // charcnt
        // v1 body: 1 ttinfo (6 bytes) + 4 chars
        buf.extend_from_slice(&(-28_800i32).to_be_bytes());
        buf.extend_from_slice(&[0u8, 0u8]);
        buf.extend_from_slice(b"PST\0");

        // v2 header (2 transitions, 2 types)
        buf.extend_from_slice(b"TZif2");
        buf.extend_from_slice(&[0u8; 15]);
        buf.extend_from_slice(&0u32.to_be_bytes()); // isutcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // isstdcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // leapcnt
        buf.extend_from_slice(&2u32.to_be_bytes()); // timecnt
        buf.extend_from_slice(&2u32.to_be_bytes()); // typecnt
        buf.extend_from_slice(&8u32.to_be_bytes()); // charcnt
        // v2 64-bit transitions
        buf.extend_from_slice(&1_000i64.to_be_bytes());
        buf.extend_from_slice(&2_000i64.to_be_bytes());
        // v2 type indices
        buf.extend_from_slice(&[1u8, 0u8]);
        // v2 ttinfo: type 0 = -28800 (std), type 1 = -25200 (dst)
        buf.extend_from_slice(&(-28_800i32).to_be_bytes());
        buf.extend_from_slice(&[0u8, 0u8]);
        buf.extend_from_slice(&(-25_200i32).to_be_bytes());
        buf.extend_from_slice(&[1u8, 4u8]);
        buf.extend_from_slice(b"PST\0PDT\0");

        let table = parse_tzif(&buf).expect("parse synthetic TZif v2");
        assert_eq!(table.offset_for_unix_secs(500).whole_seconds(), -28_800);
        assert_eq!(table.offset_for_unix_secs(1_000).whole_seconds(), -25_200);
        assert_eq!(table.offset_for_unix_secs(1_500).whole_seconds(), -25_200);
        assert_eq!(table.offset_for_unix_secs(2_500).whole_seconds(), -28_800);
        assert!(parse_tzif(b"invalid").is_none());
    }
}
