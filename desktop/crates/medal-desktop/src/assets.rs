//! Embedded SVG icon [`AssetSource`] for Medal Desktop.
//!
//! All icons are compiled directly into the binary as static UTF-8 Lucide-style `24×24` SVG
//! documents (`fill="none"`, `stroke="currentColor"`, `stroke-linecap="round"`,
//! `stroke-linejoin="round"`). GPUI 0.2.2 rasterizes each asset via `usvg`/`resvg` into a 2x
//! GPU-atlas alpha mask keyed by `(path, DevicePixels size)` and tints it using the element's
//! `text_color`.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

macro_rules! lucide_svg {
    ($body:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" "#,
            r#"fill="none" stroke="currentColor" stroke-width="1.75" "#,
            r#"stroke-linecap="round" stroke-linejoin="round">"#,
            $body,
            "</svg>"
        )
        .as_bytes()
    };
}

/// Complete table of embedded `(asset_path, svg_bytes)` entries served by [`MedalAssets`].
const ICON_ASSETS: &[(&str, &[u8])] = &[
    // --- Navigation & Chrome ---
    (
        "icons/plus.svg",
        lucide_svg!(r#"<path d="M5 12h14"/><path d="M12 5v14"/>"#),
    ),
    (
        "icons/x.svg",
        lucide_svg!(r#"<path d="M18 6 6 18"/><path d="m6 6 12 12"/>"#),
    ),
    (
        "icons/check.svg",
        lucide_svg!(r#"<path d="M20 6 9 17l-5-5"/>"#),
    ),
    (
        "icons/check-circle.svg",
        lucide_svg!(r#"<circle cx="12" cy="12" r="10"/><path d="m9 12 2 2 4-4"/>"#),
    ),
    (
        "icons/x-circle.svg",
        lucide_svg!(r#"<circle cx="12" cy="12" r="10"/><path d="m15 9-6 6"/><path d="m9 9 6 6"/>"#),
    ),
    (
        "icons/alert-triangle.svg",
        lucide_svg!(
            r#"<path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3Z"/><path d="M12 9v4"/><circle cx="12" cy="17" r="0.5" fill="currentColor"/>"#
        ),
    ),
    (
        "icons/info.svg",
        lucide_svg!(
            r#"<circle cx="12" cy="12" r="10"/><path d="M12 16v-4"/><circle cx="12" cy="8" r="0.5" fill="currentColor"/>"#
        ),
    ),
    (
        "icons/chevron-right.svg",
        lucide_svg!(r#"<path d="m9 18 6-6-6-6"/>"#),
    ),
    (
        "icons/chevron-down.svg",
        lucide_svg!(r#"<path d="m6 9 6 6 6-6"/>"#),
    ),
    (
        "icons/chevron-up.svg",
        lucide_svg!(r#"<path d="m18 15-6-6-6 6"/>"#),
    ),
    (
        "icons/chevron-left.svg",
        lucide_svg!(r#"<path d="m15 18-6-6 6-6"/>"#),
    ),
    (
        "icons/arrow-up.svg",
        lucide_svg!(r#"<path d="m5 12 7-7 7 7"/><path d="M12 19V5"/>"#),
    ),
    (
        "icons/arrow-down.svg",
        lucide_svg!(r#"<path d="M12 5v14"/><path d="m19 12-7 7-7-7"/>"#),
    ),
    (
        "icons/arrow-up-right.svg",
        lucide_svg!(r#"<path d="M7 7h10v10"/><path d="M7 17 17 7"/>"#),
    ),
    (
        "icons/external-link.svg",
        lucide_svg!(
            r#"<path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>"#
        ),
    ),
    (
        "icons/refresh-cw.svg",
        lucide_svg!(
            r#"<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/>"#
        ),
    ),
    (
        "icons/expand.svg",
        lucide_svg!(
            r#"<polyline points="15 3 21 3 21 9"/><polyline points="9 21 3 21 3 15"/><line x1="21" x2="14" y1="3" y2="10"/><line x1="3" x2="10" y1="21" y2="14"/>"#
        ),
    ),
    (
        "icons/minimize-2.svg",
        lucide_svg!(
            r#"<polyline points="4 14 10 14 10 20"/><polyline points="20 10 14 10 14 4"/><line x1="14" x2="21" y1="10" y2="3"/><line x1="3" x2="10" y1="21" y2="14"/>"#
        ),
    ),
    (
        "icons/panel-left.svg",
        lucide_svg!(r#"<rect width="18" height="18" x="3" y="3" rx="2"/><path d="M9 3v18"/>"#),
    ),
    (
        "icons/panel-right.svg",
        lucide_svg!(r#"<rect width="18" height="18" x="3" y="3" rx="2"/><path d="M15 3v18"/>"#),
    ),
    (
        "icons/settings.svg",
        lucide_svg!(
            r#"<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/>"#
        ),
    ),
    (
        "icons/search.svg",
        lucide_svg!(r#"<circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>"#),
    ),
    (
        "icons/filter.svg",
        lucide_svg!(r#"<polygon points="22 3 2 3 10 12.46 10 19 14 21 14 12.46 22 3"/>"#),
    ),
    (
        "icons/sliders-horizontal.svg",
        lucide_svg!(
            r#"<line x1="21" x2="14" y1="4" y2="4"/><line x1="10" x2="3" y1="4" y2="4"/><line x1="21" x2="12" y1="12" y2="12"/><line x1="8" x2="3" y1="12" y2="12"/><line x1="21" x2="16" y1="20" y2="20"/><line x1="12" x2="3" y1="20" y2="20"/><line x1="14" x2="14" y1="2" y2="6"/><line x1="8" x2="8" y1="10" y2="14"/><line x1="16" x2="16" y1="18" y2="22"/>"#
        ),
    ),
    // --- Editing & Actions ---
    (
        "icons/copy.svg",
        lucide_svg!(
            r#"<rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/>"#
        ),
    ),
    (
        "icons/pencil.svg",
        lucide_svg!(
            r#"<path d="M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z"/><path d="m15 5 4 4"/>"#
        ),
    ),
    (
        "icons/trash-2.svg",
        lucide_svg!(
            r#"<path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/><line x1="10" x2="10" y1="11" y2="17"/><line x1="14" x2="14" y1="11" y2="17"/>"#
        ),
    ),
    (
        "icons/rotate-ccw.svg",
        lucide_svg!(
            r#"<path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/>"#
        ),
    ),
    (
        "icons/send.svg",
        lucide_svg!(r#"<path d="m22 2-7 20-4-9-9-4Z"/><path d="M22 2 11 13"/>"#),
    ),
    (
        "icons/square.svg",
        lucide_svg!(r#"<rect width="16" height="16" x="4" y="4" rx="2"/>"#),
    ),
    (
        "icons/play.svg",
        lucide_svg!(r#"<polygon points="6 3 20 12 6 21 6 3"/>"#),
    ),
    (
        "icons/paperclip.svg",
        lucide_svg!(
            r#"<path d="m21.44 11.05-9.19 9.19a6 6 0 0 1-8.49-8.49l8.57-8.57A4 4 0 1 1 18 8.84l-8.59 8.57a2 2 0 0 1-2.83-2.83l8.49-8.48"/>"#
        ),
    ),
    (
        "icons/image.svg",
        lucide_svg!(
            r#"<rect width="18" height="18" x="3" y="3" rx="2" ry="2"/><circle cx="9" cy="9" r="2"/><path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21"/>"#
        ),
    ),
    (
        "icons/sparkles.svg",
        lucide_svg!(
            r#"<path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z"/><path d="M20 3v4"/><path d="M22 5h-4"/>"#
        ),
    ),
    (
        "icons/zap.svg",
        lucide_svg!(
            r#"<path d="M4 14a1 1 0 0 1-.78-1.63l9.9-10.2a.5.5 0 0 1 .86.46l-1.92 6.02A1 1 0 0 0 13 10h7a1 1 0 0 1 .78 1.63l-9.9 10.2a.5.5 0 0 1-.86-.46l1.92-6.02A1 1 0 0 0 11 14z"/>"#
        ),
    ),
    (
        "icons/corner-down-left.svg",
        lucide_svg!(r#"<polyline points="9 10 4 15 9 20"/><path d="M20 4v7a4 4 0 0 1-4 4H4"/>"#),
    ),
    // --- Files, Code & Tools ---
    (
        "icons/folder.svg",
        lucide_svg!(
            r#"<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>"#
        ),
    ),
    (
        "icons/folder-open.svg",
        lucide_svg!(
            r#"<path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2"/>"#
        ),
    ),
    (
        "icons/folder-plus.svg",
        lucide_svg!(
            r#"<path d="M12 10v6"/><path d="M9 13h6"/><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>"#
        ),
    ),
    (
        "icons/file.svg",
        lucide_svg!(
            r#"<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/>"#
        ),
    ),
    (
        "icons/file-plus.svg",
        lucide_svg!(
            r#"<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M9 15h6"/><path d="M12 18v-6"/>"#
        ),
    ),
    (
        "icons/file-text.svg",
        lucide_svg!(
            r#"<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/>"#
        ),
    ),
    (
        "icons/file-code.svg",
        lucide_svg!(
            r#"<path d="M10 12.5 8 15l2 2.5"/><path d="m14 12.5 2 2.5-2 2.5"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7z"/>"#
        ),
    ),
    (
        "icons/file-diff.svg",
        lucide_svg!(
            r#"<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M9 10h6"/><path d="M12 13V7"/><path d="M9 17h6"/>"#
        ),
    ),
    (
        "icons/terminal.svg",
        lucide_svg!(
            r#"<polyline points="4 17 10 11 4 5"/><line x1="12" x2="20" y1="19" y2="19"/>"#
        ),
    ),
    (
        "icons/cpu.svg",
        lucide_svg!(
            r#"<rect width="16" height="16" x="4" y="4" rx="2"/><rect width="6" height="6" x="9" y="9" rx="1"/><path d="M15 2v2"/><path d="M15 20v2"/><path d="M2 15h2"/><path d="M2 9h2"/><path d="M20 15h2"/><path d="M20 9h2"/><path d="M9 2v2"/><path d="M9 20v2"/>"#
        ),
    ),
    (
        "icons/list-checks.svg",
        lucide_svg!(
            r#"<path d="m3 17 2 2 4-4"/><path d="m3 7 2 2 4-4"/><path d="M13 6h8"/><path d="M13 12h8"/><path d="M13 18h8"/>"#
        ),
    ),
    (
        "icons/list-todo.svg",
        lucide_svg!(
            r#"<rect x="3" y="5" width="6" height="6" rx="1"/><path d="m3 17 2 2 4-4"/><path d="M13 6h8"/><path d="M13 12h8"/><path d="M13 18h8"/>"#
        ),
    ),
    (
        "icons/help-circle.svg",
        lucide_svg!(
            r#"<circle cx="12" cy="12" r="10"/><path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3"/><circle cx="12" cy="17" r="0.5" fill="currentColor"/>"#
        ),
    ),
    (
        "icons/wrench.svg",
        lucide_svg!(
            r#"<path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"/>"#
        ),
    ),
    (
        "icons/globe.svg",
        lucide_svg!(
            r#"<circle cx="12" cy="12" r="10"/><path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20"/><path d="M2 12h20"/>"#
        ),
    ),
    (
        "icons/plug.svg",
        lucide_svg!(
            r#"<path d="M12 22v-5"/><path d="M9 8V2"/><path d="M15 8V2"/><path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z"/>"#
        ),
    ),
    (
        "icons/eye.svg",
        lucide_svg!(
            r#"<path d="M2.062 12.348a1 1 0 0 1 0-.696 10.75 10.75 0 0 1 19.876 0 1 1 0 0 1 0 .696 10.75 10.75 0 0 1-19.876 0"/><circle cx="12" cy="12" r="3"/>"#
        ),
    ),
    (
        "icons/eye-off.svg",
        lucide_svg!(
            r#"<path d="M10.733 5.076a10.744 10.744 0 0 1 11.205 6.575 1 1 0 0 1 0 .696 10.747 10.747 0 0 1-1.444 2.49"/><path d="M14.084 14.158a3 3 0 0 1-4.242-4.242"/><path d="M17.479 17.499a10.75 10.75 0 0 1-15.417-5.151 1 1 0 0 1 0-.696 10.75 10.75 0 0 1 4.446-5.143"/><path d="m2 2 20 20"/>"#
        ),
    ),
    // --- Git & PR Review ---
    (
        "icons/git-branch.svg",
        lucide_svg!(
            r#"<line x1="6" x2="6" y1="3" y2="15"/><circle cx="18" cy="6" r="3"/><circle cx="6" cy="18" r="3"/><path d="M18 9a9 9 0 0 1-9 9"/>"#
        ),
    ),
    (
        "icons/git-commit.svg",
        lucide_svg!(
            r#"<circle cx="12" cy="12" r="3"/><line x1="3" x2="9" y1="12" y2="12"/><line x1="15" x2="21" y1="12" y2="12"/>"#
        ),
    ),
    (
        "icons/git-pull-request.svg",
        lucide_svg!(
            r#"<circle cx="18" cy="18" r="3"/><circle cx="6" cy="6" r="3"/><path d="M13 6h3a2 2 0 0 1 2 2v7"/><line x1="6" x2="6" y1="9" y2="21"/>"#
        ),
    ),
    (
        "icons/git-merge.svg",
        lucide_svg!(
            r#"<circle cx="18" cy="18" r="3"/><circle cx="6" cy="6" r="3"/><path d="M6 21V9a9 9 0 0 0 9 9"/>"#
        ),
    ),
    (
        "icons/diff.svg",
        lucide_svg!(r#"<path d="M12 3v14"/><path d="M5 10h14"/><path d="M5 21h14"/>"#),
    ),
    (
        "icons/history.svg",
        lucide_svg!(
            r#"<path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/><path d="M12 7v5l4 2"/>"#
        ),
    ),
    (
        "icons/upload.svg",
        lucide_svg!(
            r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="17 8 12 3 7 8"/><line x1="12" x2="12" y1="3" y2="15"/>"#
        ),
    ),
    (
        "icons/download.svg",
        lucide_svg!(
            r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" x2="12" y1="15" y2="3"/>"#
        ),
    ),
    (
        "icons/shield.svg",
        lucide_svg!(
            r#"<path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z"/>"#
        ),
    ),
    (
        "icons/shield-check.svg",
        lucide_svg!(
            r#"<path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z"/><path d="m9 12 2 2 4-4"/>"#
        ),
    ),
    (
        "icons/shield-alert.svg",
        lucide_svg!(
            r#"<path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z"/><path d="M12 8v4"/><circle cx="12" cy="16" r="0.5" fill="currentColor"/>"#
        ),
    ),
    (
        "icons/lock.svg",
        lucide_svg!(
            r#"<rect width="18" height="11" x="3" y="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/>"#
        ),
    ),
    (
        "icons/unlock.svg",
        lucide_svg!(
            r#"<rect width="18" height="11" x="3" y="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 9.9-1"/>"#
        ),
    ),
    // --- Themes, Status & Appearance ---
    (
        "icons/sun.svg",
        lucide_svg!(
            r#"<circle cx="12" cy="12" r="4"/><path d="M12 2v2"/><path d="M12 20v2"/><path d="m4.93 4.93 1.41 1.41"/><path d="m17.66 17.66 1.41 1.41"/><path d="M2 12h2"/><path d="M20 12h2"/><path d="m6.34 17.66-1.41 1.41"/><path d="m19.07 4.93-1.41 1.41"/>"#
        ),
    ),
    (
        "icons/moon.svg",
        lucide_svg!(r#"<path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z"/>"#),
    ),
    (
        "icons/monitor.svg",
        lucide_svg!(
            r#"<rect width="20" height="14" x="2" y="3" rx="2"/><line x1="8" x2="16" y1="21" y2="21"/><line x1="12" x2="12" y1="17" y2="21"/>"#
        ),
    ),
    (
        "icons/bell.svg",
        lucide_svg!(
            r#"<path d="M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/>"#
        ),
    ),
    (
        "icons/bell-off.svg",
        lucide_svg!(
            r#"<path d="M8.7 3A6 6 0 0 1 18 8a21.3 21.3 0 0 0 .6 5"/><path d="M17 17H3s3-2 3-9a4.67 4.67 0 0 1 .3-1.7"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/><path d="m2 2 20 20"/>"#
        ),
    ),
    (
        "icons/palette.svg",
        lucide_svg!(
            r#"<circle cx="13.5" cy="6.5" r=".5" fill="currentColor"/><circle cx="17.5" cy="10.5" r=".5" fill="currentColor"/><circle cx="8.5" cy="7.5" r=".5" fill="currentColor"/><circle cx="6.5" cy="12.5" r=".5" fill="currentColor"/><path d="M12 2C6.5 2 2 6.5 2 12s4.5 10 10 10c.926 0 1.648-.746 1.648-1.688 0-.437-.18-.835-.437-1.125-.29-.289-.438-.652-.438-1.125a1.64 1.64 0 0 1 1.668-1.668h1.996c3.051 0 5.555-2.503 5.555-5.554C21.965 6.012 17.461 2 12 2z"/>"#
        ),
    ),
    (
        "icons/key.svg",
        lucide_svg!(
            r#"<path d="m15.5 7.5 2.3 2.3a1 1 0 0 0 1.4 0l2.1-2.1a1 1 0 0 0 0-1.4L19 4"/><path d="m21 2-9.6 9.6"/><circle cx="7.5" cy="15.5" r="5.5"/>"#
        ),
    ),
    (
        "icons/user.svg",
        lucide_svg!(
            r#"<path d="M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2"/><circle cx="12" cy="7" r="4"/>"#
        ),
    ),
    (
        "icons/bot.svg",
        lucide_svg!(
            r#"<path d="M12 8V4H8"/><rect width="16" height="12" x="4" y="8" rx="2"/><path d="M2 14h2"/><path d="M20 14h2"/><path d="M15 13v2"/><path d="M9 13v2"/>"#
        ),
    ),
    (
        "icons/message-square.svg",
        lucide_svg!(r#"<path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/>"#),
    ),
    (
        "icons/layers.svg",
        lucide_svg!(
            r#"<path d="m12.83 2.18a2 2 0 0 0-1.66 0L2.6 6.08a1 1 0 0 0 0 1.83l8.58 3.91a2 2 0 0 0 1.66 0l8.58-3.9a1 1 0 0 0 0-1.83Z"/><path d="m22 17.65-9.17 4.16a2 2 0 0 1-1.66 0L2 17.65"/><path d="m22 12.65-9.17 4.16a2 2 0 0 1-1.66 0L2 12.65"/>"#
        ),
    ),
    (
        "icons/database.svg",
        lucide_svg!(
            r#"<ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M3 5V19A9 3 0 0 0 21 19V5"/><path d="M3 12A9 3 0 0 0 21 12"/>"#
        ),
    ),
    (
        "icons/clock.svg",
        lucide_svg!(r#"<circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/>"#),
    ),
    (
        "icons/check-square.svg",
        lucide_svg!(
            r#"<rect width="18" height="18" x="3" y="3" rx="2"/><path d="m9 12 2 2 4-4"/>"#
        ),
    ),
    (
        "icons/square-unchecked.svg",
        lucide_svg!(r#"<rect width="18" height="18" x="3" y="3" rx="2"/>"#),
    ),
    // --- Brand & Semantic Shapes ---
    (
        "icons/diamond.svg",
        lucide_svg!(
            r#"<path d="M2.7 10.3a2.41 2.41 0 0 0 0 3.41l7.59 7.59a2.41 2.41 0 0 0 3.41 0l7.59-7.59a2.41 2.41 0 0 0 0-3.41l-7.59-7.59a2.41 2.41 0 0 0-3.41 0Z"/>"#
        ),
    ),
    (
        "icons/circle.svg",
        lucide_svg!(r#"<circle cx="12" cy="12" r="9"/>"#),
    ),
    (
        "icons/circle-dot.svg",
        lucide_svg!(
            r#"<circle cx="12" cy="12" r="9"/><circle cx="12" cy="12" r="2.5" fill="currentColor"/>"#
        ),
    ),
    (
        "icons/ban.svg",
        lucide_svg!(r#"<circle cx="12" cy="12" r="10"/><path d="m4.9 4.9 14.2 14.2"/>"#),
    ),
    (
        "icons/hexagon.svg",
        lucide_svg!(
            r#"<path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/>"#
        ),
    ),
];

/// Zero-allocation static [`AssetSource`] serving embedded Lucide-style SVG icons to GPUI.
///
/// Register once on startup via `gpui::Application::new().with_assets(MedalAssets)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MedalAssets;

impl MedalAssets {
    /// Look up raw embedded SVG bytes for an asset path (for example `"icons/folder.svg"`).
    pub fn lookup(path: &str) -> Option<&'static [u8]> {
        ICON_ASSETS
            .iter()
            .find_map(|&(asset_path, bytes)| (asset_path == path).then_some(bytes))
    }

    /// Return the total number of embedded SVG icon assets registered in [`MedalAssets`].
    pub const fn asset_count() -> usize {
        ICON_ASSETS.len()
    }
}

impl AssetSource for MedalAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(Self::lookup(path).map(Cow::Borrowed))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let prefix = path.trim_end_matches('/');
        let items = ICON_ASSETS
            .iter()
            .filter_map(|&(asset_path, _)| {
                let matches = prefix.is_empty()
                    || asset_path == prefix
                    || asset_path
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('/'));
                matches.then(|| SharedString::new_static(asset_path))
            })
            .collect();
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn all_embedded_assets_are_unique_valid_24px_svgs() {
        let mut seen = HashSet::new();
        for &(path, bytes) in ICON_ASSETS {
            assert!(
                path.starts_with("icons/")
                    && std::path::Path::new(path)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg")),
                "invalid icon path format: {path}"
            );
            assert!(seen.insert(path), "duplicate icon asset path: {path}");

            let loaded = MedalAssets.load(path).ok().flatten();
            assert_eq!(loaded.as_deref(), Some(bytes));

            let xml = std::str::from_utf8(bytes).unwrap_or("");
            assert!(xml.starts_with("<svg "), "missing <svg opening tag: {path}");
            assert!(
                xml.ends_with("</svg>"),
                "missing </svg> closing tag: {path}"
            );
            assert!(
                xml.contains(r#"width="24" height="24" viewBox="0 0 24 24""#),
                "icon must use uniform 24x24 viewBox: {path}"
            );
            assert!(
                xml.contains(r#"stroke="currentColor""#),
                "icon must stroke with currentColor: {path}"
            );
            assert!(
                xml.contains("<path")
                    || xml.contains("<circle")
                    || xml.contains("<rect")
                    || xml.contains("<line")
                    || xml.contains("<polyline")
                    || xml.contains("<polygon")
                    || xml.contains("<ellipse"),
                "icon contains no drawable geometry: {path}"
            );
        }

        assert!(
            MedalAssets
                .load("icons/does-not-exist.svg")
                .ok()
                .flatten()
                .is_none()
        );
    }

    #[test]
    fn list_filters_by_prefix_and_returns_all_registered_icons() {
        let all = MedalAssets.list("").unwrap_or_default();
        assert_eq!(all.len(), MedalAssets::asset_count());

        let under_icons = MedalAssets.list("icons").unwrap_or_default();
        assert_eq!(under_icons.len(), MedalAssets::asset_count());

        let under_icons_slash = MedalAssets.list("icons/").unwrap_or_default();
        assert_eq!(under_icons_slash.len(), MedalAssets::asset_count());

        let missing = MedalAssets.list("other").unwrap_or_default();
        assert_eq!(missing, Vec::<SharedString>::new());
    }
}
