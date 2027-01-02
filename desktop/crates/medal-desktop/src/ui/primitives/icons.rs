//! Unified GPU-cached Lucide-style vector icon primitives backed by [`crate::assets::MedalAssets`].
//!
//! Every [`IconName`] variant maps to a static embedded `24×24` SVG asset rendered via
//! [`gpui::svg`]. Always pass an explicit tint `color` so GPUI paints the rasterized alpha mask
//! cleanly across both Dark and Light themes.

use gpui::{
    Div, ElementId, Hsla, InteractiveElement as _, ParentElement as _, Pixels, SharedString,
    Stateful, Styled as _, Svg, div, px, svg,
};

use crate::theme::MedalTheme;
use crate::ui::primitives::{ButtonVariant, chrome};

/// Extra-small inline icon size (`12px`, chevrons, metadata pills, compact badges).
pub const ICON_SIZE_XS: f32 = 12.0;
/// Standard compact icon size (`14px`, toolbar controls, tool cards, sidebar items).
pub const ICON_SIZE_SM: f32 = 14.0;
/// Standard control icon size (`16px`, primary buttons, empty states, composer actions).
pub const ICON_SIZE_MD: f32 = 16.0;
/// Emphasized icon size (`18px`, section headers, modal headers).
pub const ICON_SIZE_LG: f32 = 18.0;
/// Large feature icon size (`20px`, welcome mark, hero callouts).
pub const ICON_SIZE_XL: f32 = 20.0;

/// Complete catalog of embedded Lucide-style SVG icons available across Medal Desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconName {
    // --- Navigation & Chrome ---
    /// Add / new chat / attach (`+`).
    Plus,
    /// Close / dismiss / remove (`×`).
    X,
    /// Confirmation / selected checkmark.
    Check,
    /// Completed / healthy status circle with checkmark.
    CheckCircle,
    /// Failed / error status circle with cross.
    XCircle,
    /// Caution / warning triangle.
    AlertTriangle,
    /// Informational circle.
    Info,
    /// Collapsed disclosure chevron pointing right.
    ChevronRight,
    /// Expanded / dropdown chevron pointing down.
    ChevronDown,
    /// Upward chevron.
    ChevronUp,
    /// Leftward chevron.
    ChevronLeft,
    /// Upward arrow (send / ahead commits).
    ArrowUp,
    /// Downward arrow (jump to latest / behind commits).
    ArrowDown,
    /// Diagonal external/jump arrow.
    ArrowUpRight,
    /// Open external link / URL.
    ExternalLink,
    /// Reload / refresh status or catalog.
    RefreshCw,
    /// Expand drawer to full viewport (`Maximize2`).
    Expand,
    /// Collapse expanded drawer back to split view.
    Minimize2,
    /// Toggle left workspace/session sidebar.
    PanelLeft,
    /// Toggle right inspector drawer.
    PanelRight,
    /// Settings / preferences gear.
    Settings,
    /// Search / grep magnifying glass.
    Search,
    /// Filter funnel.
    Filter,
    /// Policy mode / permissions sliders.
    SlidersHorizontal,

    // --- Editing & Actions ---
    /// Copy to clipboard.
    Copy,
    /// Edit / rename pencil.
    Pencil,
    /// Delete / remove trash can.
    Trash2,
    /// Undo / restore / rewind / retry counter-clockwise arrow.
    RotateCcw,
    /// Send message paper plane.
    Send,
    /// Stop active turn / running job square.
    Square,
    /// Start / run action triangle.
    Play,
    /// Attach file paperclip.
    Paperclip,
    /// Image attachment preview.
    Image,
    /// AI thinking / reasoning sparkles.
    Sparkles,
    /// Fast / auto action lightning bolt.
    Zap,
    /// Submit / enter return glyph.
    CornerDownLeft,

    // --- Files, Code & Tools ---
    /// Closed workspace folder.
    Folder,
    /// Open workspace folder.
    FolderOpen,
    /// Create new folder.
    FolderPlus,
    /// Generic file document.
    File,
    /// Create new file document.
    FilePlus,
    /// Text / markdown / `read_file` document.
    FileText,
    /// Source code file.
    FileCode,
    /// Modified / diffed file.
    FileDiff,
    /// Shell / terminal prompt.
    Terminal,
    /// Subagent / model / compute node.
    Cpu,
    /// Completed checklist (`todo_write`).
    ListChecks,
    /// Task list with checkbox.
    ListTodo,
    /// Clarification / `ask_user` help circle.
    HelpCircle,
    /// Generic tool wrench.
    Wrench,
    /// Network / web capability globe.
    Globe,
    /// External MCP server plug.
    Plug,
    /// Reveal masked secret / API key.
    Eye,
    /// Hide masked secret / API key.
    EyeOff,

    // --- Git & PR Review ---
    /// Git branch fork.
    GitBranch,
    /// Git commit node.
    GitCommit,
    /// Git pull request.
    GitPullRequest,
    /// Git merge.
    GitMerge,
    /// Inline diff plus/minus icon.
    Diff,
    /// Commit / session history clock arrow.
    History,
    /// Push / upload.
    Upload,
    /// Pull / export / download.
    Download,
    /// OS sandbox shield.
    Shield,
    /// Verified / active sandbox shield.
    ShieldCheck,
    /// Sandbox bypass / warning shield.
    ShieldAlert,
    /// Locked / read-only / session lock.
    Lock,
    /// Unlocked / writable state.
    Unlock,

    // --- Themes, Status & Appearance ---
    /// Light theme sun.
    Sun,
    /// Dark theme moon.
    Moon,
    /// System appearance monitor.
    Monitor,
    /// Notifications enabled bell.
    Bell,
    /// Notifications muted bell.
    BellOff,
    /// Appearance / color palette.
    Palette,
    /// API key / credentials.
    Key,
    /// User avatar / human approver.
    User,
    /// Assistant / automated agent bot.
    Bot,
    /// Chat conversation bubble.
    MessageSquare,
    /// Context layers / stacked items.
    Layers,
    /// Session store / context database.
    Database,
    /// Duration / timestamp clock.
    Clock,
    /// Checked GFM task-list checkbox.
    CheckSquare,
    /// Unchecked GFM task-list checkbox.
    SquareUnchecked,

    // --- Brand & Semantic Shapes ---
    /// Medal brand diamond mark.
    Diamond,
    /// Pending / idle open circle.
    Circle,
    /// Active / in-progress dotted circle.
    CircleDot,
    /// Denied / blocked / permissions ban circle.
    Ban,
    /// Sandbox / runtime hexagon mark.
    Hexagon,
}

impl IconName {
    /// Exhaustive slice of every [`IconName`] variant for asset verification tests.
    pub const ALL: &'static [Self] = &[
        Self::Plus,
        Self::X,
        Self::Check,
        Self::CheckCircle,
        Self::XCircle,
        Self::AlertTriangle,
        Self::Info,
        Self::ChevronRight,
        Self::ChevronDown,
        Self::ChevronUp,
        Self::ChevronLeft,
        Self::ArrowUp,
        Self::ArrowDown,
        Self::ArrowUpRight,
        Self::ExternalLink,
        Self::RefreshCw,
        Self::Expand,
        Self::Minimize2,
        Self::PanelLeft,
        Self::PanelRight,
        Self::Settings,
        Self::Search,
        Self::Filter,
        Self::SlidersHorizontal,
        Self::Copy,
        Self::Pencil,
        Self::Trash2,
        Self::RotateCcw,
        Self::Send,
        Self::Square,
        Self::Play,
        Self::Paperclip,
        Self::Image,
        Self::Sparkles,
        Self::Zap,
        Self::CornerDownLeft,
        Self::Folder,
        Self::FolderOpen,
        Self::FolderPlus,
        Self::File,
        Self::FilePlus,
        Self::FileText,
        Self::FileCode,
        Self::FileDiff,
        Self::Terminal,
        Self::Cpu,
        Self::ListChecks,
        Self::ListTodo,
        Self::HelpCircle,
        Self::Wrench,
        Self::Globe,
        Self::Plug,
        Self::Eye,
        Self::EyeOff,
        Self::GitBranch,
        Self::GitCommit,
        Self::GitPullRequest,
        Self::GitMerge,
        Self::Diff,
        Self::History,
        Self::Upload,
        Self::Download,
        Self::Shield,
        Self::ShieldCheck,
        Self::ShieldAlert,
        Self::Lock,
        Self::Unlock,
        Self::Sun,
        Self::Moon,
        Self::Monitor,
        Self::Bell,
        Self::BellOff,
        Self::Palette,
        Self::Key,
        Self::User,
        Self::Bot,
        Self::MessageSquare,
        Self::Layers,
        Self::Database,
        Self::Clock,
        Self::CheckSquare,
        Self::SquareUnchecked,
        Self::Diamond,
        Self::Circle,
        Self::CircleDot,
        Self::Ban,
        Self::Hexagon,
    ];

    /// Asset path inside [`crate::assets::MedalAssets`] for this icon.
    #[allow(clippy::too_many_lines)]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Plus => "icons/plus.svg",
            Self::X => "icons/x.svg",
            Self::Check => "icons/check.svg",
            Self::CheckCircle => "icons/check-circle.svg",
            Self::XCircle => "icons/x-circle.svg",
            Self::AlertTriangle => "icons/alert-triangle.svg",
            Self::Info => "icons/info.svg",
            Self::ChevronRight => "icons/chevron-right.svg",
            Self::ChevronDown => "icons/chevron-down.svg",
            Self::ChevronUp => "icons/chevron-up.svg",
            Self::ChevronLeft => "icons/chevron-left.svg",
            Self::ArrowUp => "icons/arrow-up.svg",
            Self::ArrowDown => "icons/arrow-down.svg",
            Self::ArrowUpRight => "icons/arrow-up-right.svg",
            Self::ExternalLink => "icons/external-link.svg",
            Self::RefreshCw => "icons/refresh-cw.svg",
            Self::Expand => "icons/expand.svg",
            Self::Minimize2 => "icons/minimize-2.svg",
            Self::PanelLeft => "icons/panel-left.svg",
            Self::PanelRight => "icons/panel-right.svg",
            Self::Settings => "icons/settings.svg",
            Self::Search => "icons/search.svg",
            Self::Filter => "icons/filter.svg",
            Self::SlidersHorizontal => "icons/sliders-horizontal.svg",
            Self::Copy => "icons/copy.svg",
            Self::Pencil => "icons/pencil.svg",
            Self::Trash2 => "icons/trash-2.svg",
            Self::RotateCcw => "icons/rotate-ccw.svg",
            Self::Send => "icons/send.svg",
            Self::Square => "icons/square.svg",
            Self::Play => "icons/play.svg",
            Self::Paperclip => "icons/paperclip.svg",
            Self::Image => "icons/image.svg",
            Self::Sparkles => "icons/sparkles.svg",
            Self::Zap => "icons/zap.svg",
            Self::CornerDownLeft => "icons/corner-down-left.svg",
            Self::Folder => "icons/folder.svg",
            Self::FolderOpen => "icons/folder-open.svg",
            Self::FolderPlus => "icons/folder-plus.svg",
            Self::File => "icons/file.svg",
            Self::FilePlus => "icons/file-plus.svg",
            Self::FileText => "icons/file-text.svg",
            Self::FileCode => "icons/file-code.svg",
            Self::FileDiff => "icons/file-diff.svg",
            Self::Terminal => "icons/terminal.svg",
            Self::Cpu => "icons/cpu.svg",
            Self::ListChecks => "icons/list-checks.svg",
            Self::ListTodo => "icons/list-todo.svg",
            Self::HelpCircle => "icons/help-circle.svg",
            Self::Wrench => "icons/wrench.svg",
            Self::Globe => "icons/globe.svg",
            Self::Plug => "icons/plug.svg",
            Self::Eye => "icons/eye.svg",
            Self::EyeOff => "icons/eye-off.svg",
            Self::GitBranch => "icons/git-branch.svg",
            Self::GitCommit => "icons/git-commit.svg",
            Self::GitPullRequest => "icons/git-pull-request.svg",
            Self::GitMerge => "icons/git-merge.svg",
            Self::Diff => "icons/diff.svg",
            Self::History => "icons/history.svg",
            Self::Upload => "icons/upload.svg",
            Self::Download => "icons/download.svg",
            Self::Shield => "icons/shield.svg",
            Self::ShieldCheck => "icons/shield-check.svg",
            Self::ShieldAlert => "icons/shield-alert.svg",
            Self::Lock => "icons/lock.svg",
            Self::Unlock => "icons/unlock.svg",
            Self::Sun => "icons/sun.svg",
            Self::Moon => "icons/moon.svg",
            Self::Monitor => "icons/monitor.svg",
            Self::Bell => "icons/bell.svg",
            Self::BellOff => "icons/bell-off.svg",
            Self::Palette => "icons/palette.svg",
            Self::Key => "icons/key.svg",
            Self::User => "icons/user.svg",
            Self::Bot => "icons/bot.svg",
            Self::MessageSquare => "icons/message-square.svg",
            Self::Layers => "icons/layers.svg",
            Self::Database => "icons/database.svg",
            Self::Clock => "icons/clock.svg",
            Self::CheckSquare => "icons/check-square.svg",
            Self::SquareUnchecked => "icons/square-unchecked.svg",
            Self::Diamond => "icons/diamond.svg",
            Self::Circle => "icons/circle.svg",
            Self::CircleDot => "icons/circle-dot.svg",
            Self::Ban => "icons/ban.svg",
            Self::Hexagon => "icons/hexagon.svg",
        }
    }

    /// Static [`SharedString`] wrapper over [`Self::path`] with zero heap allocation.
    pub const fn shared_path(self) -> SharedString {
        SharedString::new_static(self.path())
    }
}

/// Render a crisp GPU-cached SVG vector icon at `size` tinted with `color`.
///
/// Always sets `.text_color(color)` directly on the [`Svg`] element because GPUI 0.2.2 reads
/// `Svg`'s own `style.text.color` rather than inheriting parent text color.
pub fn icon(name: IconName, size: Pixels, color: Hsla) -> Svg {
    svg()
        .path(name.shared_path())
        .size(size)
        .flex_shrink_0()
        .text_color(color)
}

/// Render an [`IconName`] at the extra-small `12px` preset.
pub fn icon_xs(name: IconName, color: Hsla) -> Svg {
    icon(name, px(ICON_SIZE_XS), color)
}

/// Render an [`IconName`] at the standard `14px` toolbar/inline preset.
pub fn icon_sm(name: IconName, color: Hsla) -> Svg {
    icon(name, px(ICON_SIZE_SM), color)
}

/// Render an [`IconName`] at the standard `16px` control preset.
pub fn icon_md(name: IconName, color: Hsla) -> Svg {
    icon(name, px(ICON_SIZE_MD), color)
}

/// Compact square interactive SVG icon button (`26×26`) matching [`chrome::icon_button`] styling
/// with variant-matched hover, active, and focus states.
pub fn svg_icon_button(
    id: impl Into<ElementId>,
    name: IconName,
    icon_size: Pixels,
    variant: ButtonVariant,
    theme: &MedalTheme,
) -> Stateful<Div> {
    chrome::svg_icon_button_sized(id, name, icon_size, variant, theme)
}

/// Lightweight transparent icon button with custom foreground tint and hover fill.
///
/// Useful for dense inline actions (such as sidebar hover icons or chip remove controls) where
/// callers want explicit tinting and compact dimensions without variant border chrome.
pub fn tinted_icon_button(
    id: impl Into<ElementId>,
    name: IconName,
    icon_size: Pixels,
    color: Hsla,
    hover_bg: Hsla,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(MedalTheme::radius_sm())
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(icon(name, icon_size, color))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui::AssetSource as _;

    use crate::assets::MedalAssets;

    use super::*;

    #[test]
    fn every_icon_name_resolves_to_embedded_svg_and_matches_asset_table() {
        let mut seen = HashSet::new();
        for &name in IconName::ALL {
            let path = name.path();
            assert!(seen.insert(path), "duplicate IconName path: {path}");

            let bytes = MedalAssets.load(path).ok().flatten();
            assert!(
                bytes.is_some(),
                "missing embedded SVG asset for {name:?} ({path})"
            );
            let xml = bytes.as_deref().and_then(|b| std::str::from_utf8(b).ok());
            assert!(
                xml.is_some_and(|s| s.starts_with("<svg ") && s.ends_with("</svg>")),
                "malformed SVG XML for {name:?}"
            );
        }

        // Ensure no orphaned SVG assets exist in MedalAssets without a matching IconName variant.
        assert_eq!(IconName::ALL.len(), MedalAssets::asset_count());
        let listed = MedalAssets.list("icons").unwrap_or_default();
        assert_eq!(listed.len(), IconName::ALL.len());
    }

    #[test]
    fn icon_builders_construct_cleanly_across_themes_and_variants() {
        for theme in [MedalTheme::dark(), MedalTheme::light()] {
            for &name in IconName::ALL {
                let _ = icon(name, px(ICON_SIZE_SM), theme.text_primary);
                let _ = icon_xs(name, theme.text_muted);
                let _ = icon_sm(name, theme.text_secondary);
                let _ = icon_md(name, theme.accent);
            }
            for variant in [
                ButtonVariant::Primary,
                ButtonVariant::Secondary,
                ButtonVariant::Ghost,
                ButtonVariant::Danger,
            ] {
                let _ = svg_icon_button("svg-btn", IconName::Settings, px(14.0), variant, &theme);
            }
            let _ = tinted_icon_button(
                "tinted-btn",
                IconName::Trash2,
                px(12.0),
                theme.text_muted,
                theme.danger_subtle,
            );
        }
    }
}
