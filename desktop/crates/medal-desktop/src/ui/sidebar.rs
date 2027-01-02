//! Collapsible left [`SidebarView`] hosting New Chat and Open Folder actions,
//! live cross-project thread search, collapsible Project / Folder conversation groups with quick
//! per-folder new chat, clean 1-line indented session rows with hover actions, `SessionBusy`
//! lock notices, and a single Settings footer.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    App, AppContext as _, ClickEvent, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use medal_protocol::SessionId;
use time::OffsetDateTime;

use crate::runtime::protocol::SessionListItem;
use crate::state::SessionViewModel;
use crate::state::app_state::AppState;
use crate::state::types::{SettingsSection, TabId};
use crate::theme::{MedalTheme, metrics};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome,
};
use crate::ui::titlebar::{render_folder_glyph, truncate_label};

/// Maximum resizable width of the left sidebar (`200–380px`).
pub const SIDEBAR_RESIZE_MAX_WIDTH: f32 = 380.0;
/// Milliseconds in one second.
const MS_PER_SECOND: i64 = 1_000;
/// Milliseconds in one minute.
const MS_PER_MINUTE: i64 = 60 * MS_PER_SECOND;
/// Milliseconds in one hour.
const MS_PER_HOUR: i64 = 60 * MS_PER_MINUTE;
/// Milliseconds in one 24-hour day.
const MS_PER_DAY: i64 = 24 * MS_PER_HOUR;

/// Events emitted by [`SidebarView`] for the root workbench shell to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarEvent {
    /// Start a fresh chat session in the current window (`Cmd+N`).
    NewSession,
    /// Start a fresh chat session in a specific project workspace folder.
    NewSessionInWorkspace(PathBuf),
    /// Open or focus an existing persisted session by [`SessionId`], switching workspace if needed.
    OpenSession {
        /// Target session identifier.
        id: SessionId,
        /// Optional workspace directory owning this session.
        workspace: Option<PathBuf>,
    },
    /// Persist an inline-edited session display title.
    RenameSession {
        /// Target session identifier.
        id: SessionId,
        /// New trimmed display title.
        title: String,
    },
    /// Export a persisted session's active branch to Markdown (`json: false`) or JSON (`json: true`).
    ExportSession {
        /// Target session identifier.
        id: SessionId,
        /// Export JSON when `true`, Markdown when `false`.
        json: bool,
    },
    /// Request destructive confirmation modal prior to deleting a persisted session.
    RequestDeleteSession(SessionId),
    /// Open the native OS directory picker to switch workspace folder.
    OpenWorkspaceFolder,
    /// Refresh the persisted session list from disk.
    RefreshSessions,
    /// Open the desktop settings sheet directly on `section`.
    OpenSettings(SettingsSection),
}

/// Collapsible project/folder group of persisted sessions rendered in [`SidebarView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSessionGroup<'a> {
    /// Normalized workspace directory for this group, or `None` for legacy `"Other"` sessions.
    pub workspace_root: Option<PathBuf>,
    /// Disambiguated folder label (e.g. `acme/api` vs `nova/api`), or `"Other"` for `None`.
    pub label: String,
    /// Whether this group corresponds to the window's currently active workspace.
    pub is_active_workspace: bool,
    /// Maximum `updated_at_ms` across sessions in this group (`0` when empty).
    pub latest_updated_at_ms: i64,
    /// Sessions belonging to this project, ordered descending by `updated_at_ms`.
    pub sessions: Vec<&'a SessionListItem>,
}

/// Time-based recency bucket for grouping persisted sidebar sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionRecencyGroup {
    /// Updated on the current UTC calendar day.
    Today,
    /// Updated on the previous UTC calendar day.
    Yesterday,
    /// Updated within the previous 7 days (excluding today and yesterday).
    Previous7Days,
    /// Older than 7 days.
    Earlier,
}

impl SessionRecencyGroup {
    /// Calm title-case section header label rendered above each session group.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Yesterday => "Yesterday",
            Self::Previous7Days => "Previous 7 Days",
            Self::Earlier => "Earlier",
        }
    }
}

/// Rendering context passed to [`SidebarView::render_session_list`].
struct SessionListRenderArgs<'a> {
    collapsed_workspaces: &'a [PathBuf],
    is_searching: bool,
    active_session_id: Option<SessionId>,
    now_ms: i64,
}

/// Rendering context passed to [`SidebarView::render_session_row`].
struct SessionRowRenderArgs<'a> {
    group_workspace: Option<&'a Path>,
    group_idx: usize,
    row_idx: usize,
    is_active: bool,
    now_ms: i64,
}

/// Active inline rename session state hosted directly on a sidebar row.
struct InlineRenameState {
    session_id: SessionId,
    editor: Entity<TextEditor>,
    _subscription: Subscription,
}

/// Collapsible `248px` (resizable `200–380px`) macOS thread and workspace sidebar view.
pub struct SidebarView {
    app_state: Entity<AppState>,
    search_editor: Entity<TextEditor>,
    renaming: Option<InlineRenameState>,
    session_busy_banner: Option<(SessionId, String)>,
    other_group_collapsed: bool,
    observed_session_tab: Option<TabId>,
    _app_subscription: Subscription,
    session_subscription: Option<Subscription>,
    _search_subscription: Subscription,
}

impl fmt::Debug for SidebarView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SidebarView")
            .field(
                "renaming_session",
                &self.renaming.as_ref().map(|r| r.session_id),
            )
            .field("has_busy_banner", &self.session_busy_banner.is_some())
            .field("other_group_collapsed", &self.other_group_collapsed)
            .field("observed_session_tab", &self.observed_session_tab)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<SidebarEvent> for SidebarView {}

impl SidebarView {
    /// Create a [`SidebarView`] with an embedded single-line [`TextEditor`] wired live to
    /// [`AppState::session_search`].
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let search_editor = cx.new(|cx| TextEditor::single_line("Search threads...", cx));

        let search_subscription = cx.subscribe(
            &search_editor,
            |this, editor, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Change(query) => {
                    let query = query.clone();
                    this.app_state
                        .update(cx, |state, cx| state.set_session_search(query, cx));
                }
                TextEditorEvent::Cancel => {
                    let has_text = !editor.read(cx).text().is_empty();
                    if has_text {
                        editor.update(cx, TextEditor::clear);
                    }
                }
                TextEditorEvent::Submit
                | TextEditorEvent::PasteImage(_)
                | TextEditorEvent::Focus
                | TextEditorEvent::Blur
                | TextEditorEvent::CursorMoved { .. } => {}
            },
        );

        let app_subscription = cx.observe(&app_state, |this, _state, cx| {
            this.sync_active_session_observer(cx);
            cx.notify();
        });

        let mut view = Self {
            app_state,
            search_editor,
            renaming: None,
            session_busy_banner: None,
            other_group_collapsed: false,
            observed_session_tab: None,
            _app_subscription: app_subscription,
            session_subscription: None,
            _search_subscription: search_subscription,
        };
        view.sync_active_session_observer(cx);
        view
    }

    /// Borrow the embedded session-search [`TextEditor`] entity.
    pub const fn search_editor(&self) -> &Entity<TextEditor> {
        &self.search_editor
    }

    /// Focus the embedded session search input field.
    pub fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_editor.update(cx, |ed, cx| ed.focus(window, cx));
    }

    /// Clear the session search input and reset [`AppState::session_search`].
    pub fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search_editor.update(cx, TextEditor::clear);
        self.app_state
            .update(cx, |state, cx| state.set_session_search(String::new(), cx));
    }

    /// Whether any editor inside the sidebar (search or inline rename) has active IME preedit.
    pub fn has_composing_editor(&self, cx: &App) -> bool {
        self.search_editor.read(cx).is_composing()
            || self
                .renaming
                .as_ref()
                .is_some_and(|r| r.editor.read(cx).is_composing())
    }

    /// Whether any editor inside the sidebar currently holds window focus.
    pub fn has_focused_editor(&self, window: &Window, cx: &App) -> bool {
        self.search_editor.read(cx).is_focused(window)
            || self
                .renaming
                .as_ref()
                .is_some_and(|r| r.editor.read(cx).is_focused(window))
    }

    /// Enter inline rename mode for `session_id`, prefilling and focusing a single-line
    /// [`TextEditor`] directly on the target row.
    pub fn begin_rename(
        &mut self,
        session_id: SessionId,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = current_title.to_owned();
        let editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("Thread title...", cx);
            ed.set_text(initial, cx);
            ed
        });

        let subscription = cx.subscribe(
            &editor,
            move |this, _editor, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => {
                    this.commit_rename(cx);
                }
                TextEditorEvent::Cancel => {
                    this.cancel_rename(cx);
                }
                TextEditorEvent::Change(_)
                | TextEditorEvent::PasteImage(_)
                | TextEditorEvent::Focus
                | TextEditorEvent::Blur
                | TextEditorEvent::CursorMoved { .. } => {}
            },
        );

        editor.update(cx, |ed, cx| ed.focus(window, cx));

        self.renaming = Some(InlineRenameState {
            session_id,
            editor,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Commit the active inline rename if non-empty, emitting [`SidebarEvent::RenameSession`].
    pub fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.renaming.take() else {
            return;
        };
        let title = state.editor.read(cx).text().trim().to_owned();
        if !title.is_empty() {
            cx.emit(SidebarEvent::RenameSession {
                id: state.session_id,
                title,
            });
        }
        cx.notify();
    }

    /// Abort inline rename mode without emitting a rename event.
    pub fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming.take().is_some() {
            cx.notify();
        }
    }

    /// Set or clear an explicit sidebar-level `SessionBusy` lock conflict warning banner.
    pub fn set_session_busy_banner(
        &mut self,
        banner: Option<(SessionId, String)>,
        cx: &mut Context<Self>,
    ) {
        if self.session_busy_banner != banner {
            self.session_busy_banner = banner;
            cx.notify();
        }
    }

    fn sync_active_session_observer(&mut self, cx: &mut Context<Self>) {
        let (active_tab_id, active_session) = {
            let state = self.app_state.read(cx);
            (state.active_tab, state.active_session())
        };

        if self.observed_session_tab == active_tab_id
            && (active_session.is_some() == self.session_subscription.is_some())
        {
            return;
        }

        self.observed_session_tab = active_tab_id;
        self.session_subscription =
            active_session.map(|session| cx.observe(&session, |_this, _session, cx| cx.notify()));
    }

    fn render_action_row(width: f32, theme: &MedalTheme, cx: &Context<Self>) -> Div {
        let button = |id: &'static str, icon, label: &'static str, action: SidebarEvent| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .h(px(32.))
                .rounded(px(8.))
                .bg(theme.bg_elevated)
                .border_1()
                .border_color(theme.border)
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_primary)
                .whitespace_nowrap()
                .cursor_pointer()
                .hover(|s| {
                    s.bg(theme.bg_surface_hover)
                        .border_color(theme.border_strong)
                })
                .active(|s| s.bg(theme.bg_surface_active))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(action.clone())))
                .child(chrome::toolbar_icon(icon, theme.text_primary))
                .child(div().min_w_0().truncate().child(label))
        };

        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(MedalTheme::space_2())
            .px(MedalTheme::space_3())
            .pt(px(10.))
            .pb(MedalTheme::space_2())
            .child(button(
                "sidebar-new-chat",
                chrome::ToolbarIcon::Plus,
                "New Chat",
                SidebarEvent::NewSession,
            ))
            .child(button(
                "sidebar-open-folder",
                chrome::ToolbarIcon::Folder,
                if width < 236. { "Open" } else { "Open Folder" },
                SidebarEvent::OpenWorkspaceFolder,
            ))
    }

    fn render_search_box(
        &self,
        has_query: bool,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let clear_btn = has_query.then(|| {
            let hover_bg = theme.bg_surface_hover;
            let text_primary = theme.text_primary;
            div()
                .id("sidebar-clear-search")
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(MedalTheme::radius_sm())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(text_primary))
                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                    this.clear_search(cx);
                }))
                .child("×")
        });

        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(MedalTheme::space_3())
            .pb(MedalTheme::space_2())
            .child(
                div()
                    .debug_selector(|| "sidebar-search".into())
                    .flex_1()
                    .min_w_0()
                    .child(self.search_editor.clone()),
            )
            .children(clear_btn)
    }

    fn render_session_busy_banner(
        busy_message: &str,
        dismissible: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let dismiss_btn = dismissible.then(|| {
            div()
                .id("sidebar-dismiss-busy")
                .flex()
                .items_center()
                .justify_center()
                .size(px(18.0))
                .rounded(MedalTheme::radius_sm())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.warning)
                .cursor_pointer()
                .hover({
                    let hover_bg = theme.bg_surface_hover;
                    move |s| s.bg(hover_bg)
                })
                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                    this.set_session_busy_banner(None, cx);
                    if let Some(session) = this.app_state.read(cx).active_session() {
                        session.update(cx, SessionViewModel::clear_session_busy_error);
                    }
                }))
                .child("×")
        });

        let refresh_btn = chrome::button(
            "sidebar-busy-refresh",
            "Refresh",
            ButtonVariant::Secondary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
            this.session_busy_banner = None;
            if let Some(session) = this.app_state.read(cx).active_session() {
                session.update(cx, SessionViewModel::clear_session_busy_error);
            }
            cx.emit(SidebarEvent::RefreshSessions);
            cx.notify();
        }));

        div()
            .mx(MedalTheme::space_3())
            .mb(MedalTheme::space_2())
            .p(px(8.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.warning_subtle)
            .border_1()
            .border_color(theme.warning.opacity(0.45))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(chrome::status_dot(BadgeTone::Warning, theme))
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.warning)
                                    .child("Session Locked"),
                            ),
                    )
                    .children(dismiss_btn),
            )
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_secondary)
                    .child(truncate_label(busy_message, 120)),
            )
            .child(div().flex().justify_end().child(refresh_btn))
    }

    fn render_project_new_button(
        group_idx: usize,
        ws_for_new: PathBuf,
        is_active_workspace: bool,
        group_name: SharedString,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let new_btn_id = SharedString::from(format!("sidebar-project-new-{group_idx}"));
        let rest_opacity = if is_active_workspace { 0.7 } else { 0.0 };
        let action_hover_bg = theme.bg_elevated;
        let active_bg = theme.bg_surface_active;
        let text_primary = theme.text_primary;

        let btn = div()
            .id(new_btn_id)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(20.0))
            .rounded(MedalTheme::radius_sm())
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_muted)
            .opacity(rest_opacity)
            .group_hover(group_name, |s| s.opacity(1.0))
            .cursor_pointer()
            .hover(move |s| s.bg(action_hover_bg).text_color(text_primary))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
                this.cancel_rename(cx);
                cx.emit(SidebarEvent::NewSessionInWorkspace(ws_for_new.clone()));
            }))
            .child("+");
        #[cfg(test)]
        let btn = btn.debug_selector(move || format!("sidebar-project-new-{group_idx}"));
        btn
    }

    fn render_project_group_header(
        group_idx: usize,
        group: &ProjectSessionGroup<'_>,
        is_collapsed: bool,
        is_searching: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let header_id = SharedString::from(format!("sidebar-project-header-{group_idx}"));
        let group_name = SharedString::from(format!("sidebar-project-group-{group_idx}"));
        let hover_bg = theme.bg_surface_hover;

        let active_dot = group.is_active_workspace.then(|| {
            div()
                .flex_shrink_0()
                .size(px(5.0))
                .rounded_full()
                .bg(theme.accent)
        });
        let collapsed_count = (is_collapsed && !group.sessions.is_empty()).then(|| {
            div()
                .flex_shrink_0()
                .px(px(4.0))
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .whitespace_nowrap()
                .child(group.sessions.len().to_string())
        });
        let new_chat_btn = group.workspace_root.clone().map(|ws| {
            Self::render_project_new_button(
                group_idx,
                ws,
                group.is_active_workspace,
                group_name.clone(),
                theme,
                cx,
            )
        });
        let (label_weight, label_color) = if group.is_active_workspace {
            (FontWeight::SEMIBOLD, theme.text_primary)
        } else {
            (FontWeight::MEDIUM, theme.text_secondary)
        };
        let label_el = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_size(MedalTheme::text_xs())
            .font_weight(label_weight)
            .text_color(label_color)
            .child(SharedString::from(group.label.clone()));

        let ws_for_toggle = group.workspace_root.clone();
        let header_row = div()
            .id(header_id)
            .group(group_name)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .w_full()
            .h(px(28.0))
            .px(px(6.0))
            .rounded(MedalTheme::radius_md())
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                if is_searching {
                    return;
                }
                if let Some(ws) = &ws_for_toggle {
                    this.app_state.update(cx, |state, cx| {
                        let _ = state.toggle_workspace_collapsed(ws, cx);
                    });
                } else {
                    this.other_group_collapsed = !this.other_group_collapsed;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(10.0))
                            .text_size(px(10.0))
                            .text_color(theme.text_muted)
                            .child(if is_collapsed { "▸" } else { "▾" }),
                    )
                    .child(render_folder_glyph(theme))
                    .child(label_el)
                    .children(active_dot)
                    .children(collapsed_count),
            )
            .children(new_chat_btn);

        #[cfg(test)]
        let header_row =
            header_row.debug_selector(move || format!("sidebar-project-header-{group_idx}"));

        div()
            .px(MedalTheme::space_2())
            .pt(if group_idx == 0 { px(4.0) } else { px(8.0) })
            .child(header_row)
    }

    fn render_session_row(
        &self,
        item: &SessionListItem,
        args: &SessionRowRenderArgs<'_>,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let session_id = item.id;
        let is_active = args.is_active;
        let now_ms = args.now_ms;
        let (group_idx, row_idx) = (args.group_idx, args.row_idx);
        let _ = (group_idx, row_idx);
        let session_workspace = args
            .group_workspace
            .map(Path::to_path_buf)
            .or_else(|| item.workspace_root.clone());
        let display_title = short_session_title(item);
        let is_renaming = self
            .renaming
            .as_ref()
            .is_some_and(|rename| rename.session_id == session_id);

        if is_renaming && let Some(rename) = &self.renaming {
            return Self::render_inline_rename_row(session_id, &rename.editor, theme, cx);
        }

        let group_name = SharedString::from(format!("sidebar-session-group-{session_id}"));
        let row_id = SharedString::from(format!("sidebar-session-row-{session_id}"));
        let relative_time = format_relative_timestamp(item.updated_at_ms, now_ms);

        let (bg, hover_bg, title_weight, title_color) = if is_active {
            (
                theme.bg_surface_active,
                theme.bg_surface_active,
                FontWeight::MEDIUM,
                theme.text_primary,
            )
        } else {
            (
                theme.bg_canvas.opacity(0.0),
                theme.bg_surface_hover,
                FontWeight::NORMAL,
                theme.text_secondary,
            )
        };
        let hover_actions = Self::render_session_row_actions(
            session_id,
            &display_title,
            group_name.clone(),
            theme,
            cx,
        );

        let mut row = div()
            .id(row_id)
            .group(group_name)
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .w_full()
            .h(px(30.0))
            .px(px(8.0))
            .rounded(MedalTheme::radius_md())
            .bg(bg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.cancel_rename(cx);
                cx.emit(SidebarEvent::OpenSession {
                    id: session_id,
                    workspace: session_workspace.clone(),
                });
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(MedalTheme::text_sm())
                    .font_weight(title_weight)
                    .text_color(title_color)
                    .child(SharedString::from(display_title)),
            )
            .child(hover_actions)
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .text_color(theme.text_muted)
                    .whitespace_nowrap()
                    .child(relative_time),
            );

        if is_active {
            row = row.child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .top(px(6.0))
                    .bottom(px(6.0))
                    .w(px(2.5))
                    .rounded_full()
                    .bg(theme.accent),
            );
        }

        #[cfg(test)]
        let row = row.debug_selector(move || format!("sidebar-session-row-{group_idx}-{row_idx}"));

        div().w_full().child(row)
    }

    fn render_session_row_actions(
        session_id: SessionId,
        current_title: &str,
        group_name: SharedString,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let rename_btn_id = SharedString::from(format!("sidebar-rename-{session_id}"));
        let export_btn_id = SharedString::from(format!("sidebar-export-{session_id}"));
        let delete_btn_id = SharedString::from(format!("sidebar-delete-{session_id}"));
        let action_hover_bg = theme.bg_elevated;
        let danger_hover_bg = theme.danger_subtle;
        let danger_color = theme.danger;
        let text_primary = theme.text_primary;
        let title_for_rename = current_title.to_owned();

        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(1.0))
            .opacity(0.0)
            .group_hover(group_name, |s| s.opacity(1.0))
            .child(
                div()
                    .id(rename_btn_id)
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded(MedalTheme::radius_sm())
                    .text_size(px(10.5))
                    .text_color(theme.text_muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(action_hover_bg).text_color(text_primary))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.begin_rename(session_id, &title_for_rename, window, cx);
                    }))
                    .child("✎"),
            )
            .child(
                div()
                    .id(export_btn_id)
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded(MedalTheme::radius_sm())
                    .text_size(px(10.5))
                    .text_color(theme.text_muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(action_hover_bg).text_color(text_primary))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |_this, ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        cx.emit(SidebarEvent::ExportSession {
                            id: session_id,
                            json: ev.modifiers().shift,
                        });
                    }))
                    .child("↓"),
            )
            .child(
                div()
                    .id(delete_btn_id)
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded(MedalTheme::radius_sm())
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(danger_hover_bg).text_color(danger_color))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        cx.emit(SidebarEvent::RequestDeleteSession(session_id));
                    }))
                    .child("×"),
            )
    }

    fn render_inline_rename_row(
        session_id: SessionId,
        editor: &Entity<TextEditor>,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let save_id = SharedString::from(format!("sidebar-rename-save-{session_id}"));
        let cancel_id = SharedString::from(format!("sidebar-rename-cancel-{session_id}"));

        div().w_full().child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .p(px(8.0))
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_elevated)
                .border_1()
                .border_color(theme.border_focus)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(editor.clone())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(4.0))
                        .child(
                            chrome::button(
                                cancel_id,
                                "Cancel",
                                ButtonVariant::Ghost,
                                ButtonSize::Sm,
                                theme,
                            )
                            .on_click(cx.listener(
                                |this, _ev: &ClickEvent, _window, cx| {
                                    cx.stop_propagation();
                                    this.cancel_rename(cx);
                                },
                            )),
                        )
                        .child(
                            chrome::button(
                                save_id,
                                "Save",
                                ButtonVariant::Primary,
                                ButtonSize::Sm,
                                theme,
                            )
                            .on_click(cx.listener(
                                |this, _ev: &ClickEvent, _window, cx| {
                                    cx.stop_propagation();
                                    this.commit_rename(cx);
                                },
                            )),
                        ),
                ),
        )
    }

    fn render_footer(provider_ready: bool, theme: &MedalTheme, cx: &Context<Self>) -> Div {
        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let text_primary = theme.text_primary;
        let target_section = if provider_ready {
            SettingsSection::Appearance
        } else {
            SettingsSection::Models
        };

        let mut settings_row = div()
            .id("sidebar-footer-settings")
            .w_full()
            .h(px(30.0))
            .px(px(10.0))
            .rounded(MedalTheme::radius_md())
            .flex()
            .items_center()
            .justify_between()
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(SidebarEvent::OpenSettings(target_section));
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child("⚙")
                    .child("Settings"),
            );

        if !provider_ready {
            settings_row = settings_row.child(chrome::status_dot(BadgeTone::Warning, theme));
        }

        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .child(chrome::divider(theme))
            .child(
                div()
                    .px(MedalTheme::space_2())
                    .py(px(6.0))
                    .child(settings_row),
            )
    }

    fn render_session_list(
        &self,
        groups: &[ProjectSessionGroup<'_>],
        args: &SessionListRenderArgs<'_>,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let mut list_container = div()
            .id("sidebar-session-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(1.0))
            .py(MedalTheme::space_1())
            .overflow_y_scroll();

        if groups.is_empty() {
            if args.is_searching {
                list_container = list_container
                    .child(chrome::empty_state(
                        "No matching threads",
                        "Try another query.",
                        theme,
                    ))
                    .child(
                        div().flex().justify_center().child(
                            chrome::button(
                                "sidebar-empty-clear-search",
                                "Clear search",
                                ButtonVariant::Secondary,
                                ButtonSize::Sm,
                                theme,
                            )
                            .on_click(cx.listener(
                                |this, _ev: &ClickEvent, _window, cx| {
                                    this.clear_search(cx);
                                },
                            )),
                        ),
                    );
            } else {
                list_container = list_container.child(chrome::empty_state(
                    "No threads yet",
                    "Start a conversation.",
                    theme,
                ));
            }
        } else {
            for (group_idx, group) in groups.iter().enumerate() {
                let is_collapsed = is_project_group_collapsed(
                    group,
                    args.collapsed_workspaces,
                    self.other_group_collapsed,
                    args.is_searching,
                );
                list_container = list_container.child(Self::render_project_group_header(
                    group_idx,
                    group,
                    is_collapsed,
                    args.is_searching,
                    theme,
                    cx,
                ));

                if !is_collapsed {
                    let mut children_col = div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .ml(px(14.0))
                        .pl(px(6.0))
                        .pr(MedalTheme::space_2())
                        .border_l_1()
                        .border_color(theme.border_subtle);

                    if group.sessions.is_empty() {
                        children_col = children_col.child(
                            div()
                                .h(px(26.0))
                                .px(px(8.0))
                                .flex()
                                .items_center()
                                .text_size(MedalTheme::text_xs())
                                .text_color(theme.text_muted)
                                .child("No threads yet"),
                        );
                    } else {
                        for (row_idx, &item) in group.sessions.iter().enumerate() {
                            let row_args = SessionRowRenderArgs {
                                group_workspace: group.workspace_root.as_deref(),
                                group_idx,
                                row_idx,
                                is_active: args.active_session_id == Some(item.id),
                                now_ms: args.now_ms,
                            };
                            children_col = children_col
                                .child(self.render_session_row(item, &row_args, theme, cx));
                        }
                    }

                    list_container = list_container.child(children_col);
                }
            }
        }

        list_container
    }
}

/// Preserve the composer controls when both side panels are open at minimum width.
pub(super) fn visible_sidebar_width(state: &AppState, window: &Window) -> f32 {
    let limit = if state.inspector_open && state.active_tab.is_some() {
        let available = f32::from(window.viewport_size().width)
            - metrics::INSPECTOR_MIN_WIDTH
            - metrics::CHAT_MIN_WIDTH
            - 8.0;
        available.clamp(metrics::SIDEBAR_MIN_WIDTH, SIDEBAR_RESIZE_MAX_WIDTH)
    } else {
        SIDEBAR_RESIZE_MAX_WIDTH
    };
    state
        .preferences
        .sidebar_width
        .clamp(metrics::SIDEBAR_MIN_WIDTH, limit)
}

impl Render for SidebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let now_ms = current_unix_ms();

        let (
            sidebar_width,
            recent_workspaces,
            collapsed_workspaces,
            active_workspace,
            active_session_id,
            search_query,
            filtered_sessions,
            active_session_entity,
        ) = {
            let state = self.app_state.read(cx);
            let active_tab = state.active_tab_entry();
            let filtered: Vec<SessionListItem> =
                state.filtered_sessions().into_iter().cloned().collect();
            (
                visible_sidebar_width(state, window),
                state.preferences.recent_workspaces.clone(),
                state.preferences.collapsed_workspaces.clone(),
                active_tab.map(|t| t.workspace_root.clone()),
                active_tab.and_then(|t| t.session_id),
                state.session_search.clone(),
                filtered,
                state.active_session(),
            )
        };

        let is_searching = !search_query.trim().is_empty();
        let filtered_refs: Vec<&SessionListItem> = filtered_sessions.iter().collect();
        let groups = group_sessions_by_project(
            &filtered_refs,
            active_workspace.as_deref(),
            &recent_workspaces,
            is_searching,
        );

        let (active_busy_error, provider_ready) =
            active_session_entity
                .as_ref()
                .map_or((None, true), |entity| {
                    let model = &entity.read(cx).model;
                    (model.session_busy_error.clone(), model.provider_ready)
                });

        let busy_banner = if let Some((_, msg)) = &self.session_busy_banner {
            Some(Self::render_session_busy_banner(msg, true, &theme, cx))
        } else {
            active_busy_error
                .as_deref()
                .map(|msg| Self::render_session_busy_banner(msg, true, &theme, cx))
        };

        let list_args = SessionListRenderArgs {
            collapsed_workspaces: &collapsed_workspaces,
            is_searching,
            active_session_id,
            now_ms,
        };
        let list_container = self.render_session_list(&groups, &list_args, &theme, cx);

        div()
            .id("medal-sidebar")
            .flex()
            .flex_col()
            .w(px(sidebar_width))
            .h_full()
            .flex_shrink_0()
            .bg(theme.bg_sidebar)
            .border_r_1()
            .border_color(theme.border)
            .font_family(MedalTheme::ui_font())
            .text_color(theme.text_primary)
            .child(Self::render_action_row(sidebar_width, &theme, cx))
            .child(self.render_search_box(is_searching, &theme, cx))
            .children(busy_banner)
            .child(chrome::divider(&theme))
            .child(list_container)
            .child(Self::render_footer(provider_ready, &theme, cx))
    }
}

/// Format a UTC Unix millisecond timestamp relative to `now_ms` for compact sidebar display.
///
/// Produces `"just now"`, `"5m"`, `"2h"`, `"Yesterday"`, `"3d"`, `"Jan 15"` (same
/// UTC year), or `"2025-11-03"` (different UTC year).
pub fn format_relative_timestamp(timestamp_ms: i64, now_ms: i64) -> String {
    let delta_ms = now_ms.saturating_sub(timestamp_ms);
    if delta_ms < MS_PER_MINUTE {
        return "now".to_owned();
    }
    if delta_ms < MS_PER_HOUR {
        let mins = delta_ms / MS_PER_MINUTE;
        return format!("{mins}m");
    }
    if delta_ms < MS_PER_DAY {
        let hours = delta_ms / MS_PER_HOUR;
        return format!("{hours}h");
    }
    let days = delta_ms / MS_PER_DAY;
    if days == 1 {
        return "1d".to_owned();
    }
    if days < 7 {
        return format!("{days}d");
    }

    let ts_secs = timestamp_ms.div_euclid(MS_PER_SECOND);
    let now_secs = now_ms.div_euclid(MS_PER_SECOND);
    if let (Ok(ts_dt), Ok(now_dt)) = (
        OffsetDateTime::from_unix_timestamp(ts_secs),
        OffsetDateTime::from_unix_timestamp(now_secs),
    ) {
        if ts_dt.year() == now_dt.year() {
            return format!("{} {}", month_short_name(ts_dt.month()), ts_dt.day());
        }
        return format!(
            "{:04}-{:02}-{:02}",
            ts_dt.year(),
            u8::from(ts_dt.month()),
            ts_dt.day()
        );
    }

    format!("{days}d")
}

/// Truncate a canonical workspace path cleanly, collapsing `$HOME` to `~`.
pub fn truncate_workspace_path(path: &Path, max_chars: usize) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    truncate_workspace_path_with_home(path, home.as_deref(), max_chars)
}

/// Deterministic variant of [`truncate_workspace_path`] accepting an explicit `home` directory.
pub fn truncate_workspace_path_with_home(
    path: &Path,
    home: Option<&Path>,
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let raw = match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rel) if rel.as_os_str().is_empty() => "~".to_owned(),
        Some(rel) => format!("~/{}", rel.display()),
        None => path.display().to_string(),
    };

    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= max_chars {
        return raw;
    }
    if max_chars <= 3 {
        return "…".repeat(max_chars.min(1));
    }

    let prefix_len = if raw.starts_with("~/") {
        2
    } else if raw.starts_with('/') {
        1
    } else {
        (max_chars / 3).max(1)
    };
    let ellipsis = '…';
    let available_tail = max_chars.saturating_sub(prefix_len + 1);
    if available_tail == 0 {
        return truncate_label(&raw, max_chars);
    }

    let tail_start = chars.len().saturating_sub(available_tail);
    let aligned_tail_start = chars[tail_start..]
        .iter()
        .position(|&c| c == '/')
        .map(|rel| tail_start + rel)
        .filter(|&idx| idx < chars.len().saturating_sub(1))
        .unwrap_or(tail_start);

    let mut out = String::with_capacity(max_chars + 4);
    for &c in &chars[..prefix_len.min(chars.len())] {
        out.push(c);
    }
    out.push(ellipsis);
    for &c in &chars[aligned_tail_start..] {
        out.push(c);
    }
    out
}

/// Resolve a non-empty display title for a [`SessionListItem`], falling back to a short session ID.
pub fn short_session_title(item: &SessionListItem) -> String {
    let trimmed = item.title.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let id_str = item.id.to_string();
    let short_id: String = id_str.chars().take(8).collect();
    format!("Session {short_id}")
}

/// Normalize trailing path separators purely in memory without touching the filesystem.
pub fn normalize_workspace_path_pure(path: &Path) -> PathBuf {
    let normalized: PathBuf = path.components().collect();
    if normalized.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        normalized
    }
}

/// Group `sessions` by normalized project workspace folder.
///
/// When `is_searching` is `false`, returns the union of `active_workspace`, `recent_workspaces`,
/// and every workspace present in `sessions`, pinning `active_workspace` first (even if empty),
/// sorting remaining project folders by `latest_updated_at_ms` descending (breaking ties by
/// `recent_workspaces` order, then alphabetical label), and appending `"Other"`
/// (`workspace_root: None`) last only if legacy sessions without a workspace exist.
///
/// When `is_searching` is `true`, returns only groups containing at least one matching session.
pub fn group_sessions_by_project<'a>(
    sessions: &[&'a SessionListItem],
    active_workspace: Option<&Path>,
    recent_workspaces: &[PathBuf],
    is_searching: bool,
) -> Vec<ProjectSessionGroup<'a>> {
    let active_norm = active_workspace
        .filter(|p| !p.as_os_str().is_empty())
        .map(normalize_workspace_path_pure);

    let mut recent_order: Vec<PathBuf> = Vec::new();
    let mut recent_rank: HashMap<PathBuf, usize> = HashMap::new();
    for ws in recent_workspaces {
        if ws.as_os_str().is_empty() {
            continue;
        }
        let norm = normalize_workspace_path_pure(ws);
        if !recent_rank.contains_key(&norm) {
            let rank = recent_order.len();
            recent_rank.insert(norm.clone(), rank);
            recent_order.push(norm);
        }
    }

    let mut by_workspace: HashMap<PathBuf, Vec<&'a SessionListItem>> = HashMap::new();
    let mut session_workspaces: Vec<PathBuf> = Vec::new();
    let mut other_sessions: Vec<&'a SessionListItem> = Vec::new();

    for &item in sessions {
        if let Some(ws) = item
            .workspace_root
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
        {
            let norm = normalize_workspace_path_pure(ws);
            if !by_workspace.contains_key(&norm) {
                session_workspaces.push(norm.clone());
            }
            by_workspace.entry(norm).or_default().push(item);
        } else {
            other_sessions.push(item);
        }
    }

    let mut all_known_workspaces: Vec<PathBuf> = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !all_known_workspaces.contains(&path) {
            all_known_workspaces.push(path);
        }
    };
    if let Some(active) = &active_norm {
        push_unique(active.clone());
    }
    for ws in &recent_order {
        push_unique(ws.clone());
    }
    for ws in &session_workspaces {
        push_unique(ws.clone());
    }

    let label_map: HashMap<PathBuf, String> = workspace_chip_labels(&all_known_workspaces)
        .into_iter()
        .collect();

    let displayed_workspaces: Vec<PathBuf> = if is_searching {
        session_workspaces
    } else {
        all_known_workspaces
    };

    let mut groups: Vec<ProjectSessionGroup<'a>> = displayed_workspaces
        .into_iter()
        .map(|ws| {
            let mut group_sessions = by_workspace.remove(&ws).unwrap_or_default();
            group_sessions.sort_by_key(|item| std::cmp::Reverse(item.updated_at_ms));
            let latest_updated_at_ms = group_sessions.first().map_or(0, |s| s.updated_at_ms);
            let is_active_workspace = active_norm.as_ref().is_some_and(|active| active == &ws);
            let label = label_map
                .get(&ws)
                .cloned()
                .unwrap_or_else(|| "Workspace".to_owned());
            ProjectSessionGroup {
                workspace_root: Some(ws),
                label,
                is_active_workspace,
                latest_updated_at_ms,
                sessions: group_sessions,
            }
        })
        .collect();

    sort_project_groups(&mut groups, &recent_rank);

    if !other_sessions.is_empty() {
        other_sessions.sort_by_key(|item| std::cmp::Reverse(item.updated_at_ms));
        let latest_updated_at_ms = other_sessions.first().map_or(0, |s| s.updated_at_ms);
        groups.push(ProjectSessionGroup {
            workspace_root: None,
            label: "Other".to_owned(),
            is_active_workspace: false,
            latest_updated_at_ms,
            sessions: other_sessions,
        });
    }

    groups
}

fn sort_project_groups(
    groups: &mut [ProjectSessionGroup<'_>],
    recent_rank: &HashMap<PathBuf, usize>,
) {
    groups.sort_by(|a, b| {
        b.is_active_workspace
            .cmp(&a.is_active_workspace)
            .then_with(|| a.sessions.is_empty().cmp(&b.sessions.is_empty()))
            .then_with(|| b.latest_updated_at_ms.cmp(&a.latest_updated_at_ms))
            .then_with(|| {
                let rank_a = a
                    .workspace_root
                    .as_ref()
                    .and_then(|p| recent_rank.get(p))
                    .copied()
                    .unwrap_or(usize::MAX);
                let rank_b = b
                    .workspace_root
                    .as_ref()
                    .and_then(|p| recent_rank.get(p))
                    .copied()
                    .unwrap_or(usize::MAX);
                rank_a.cmp(&rank_b)
            })
            .then_with(|| {
                a.label
                    .to_ascii_lowercase()
                    .cmp(&b.label.to_ascii_lowercase())
            })
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.workspace_root.cmp(&b.workspace_root))
    });
}

/// Return whether a [`ProjectSessionGroup`] should render collapsed.
///
/// While searching (`is_searching == true`), all matching groups auto-expand without mutating
/// persisted collapse state.
pub fn is_project_group_collapsed(
    group: &ProjectSessionGroup<'_>,
    collapsed_workspaces: &[PathBuf],
    other_group_collapsed: bool,
    is_searching: bool,
) -> bool {
    if is_searching {
        return false;
    }
    match &group.workspace_root {
        Some(ws) => collapsed_workspaces
            .iter()
            .any(|collapsed| normalize_workspace_path_pure(collapsed) == *ws),
        None => other_group_collapsed,
    }
}

/// Format concise labels for project folders, disambiguating duplicate basenames.
pub fn workspace_chip_labels(paths: &[PathBuf]) -> Vec<(PathBuf, String)> {
    paths
        .iter()
        .map(|path| {
            let basename = path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Workspace");
            let collides = paths.iter().any(|other| {
                other != path
                    && other
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|b| b == basename)
            });
            let label = if collides {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .map_or_else(
                        || basename.to_owned(),
                        |parent| format!("{parent}/{basename}"),
                    )
            } else {
                basename.to_owned()
            };
            (path.clone(), label)
        })
        .collect()
}

/// Classify a session timestamp into a [`SessionRecencyGroup`] relative to `now_ms`.
pub fn classify_session_recency(timestamp_ms: i64, now_ms: i64) -> SessionRecencyGroup {
    let ts_secs = timestamp_ms.div_euclid(MS_PER_SECOND);
    let now_secs = now_ms.div_euclid(MS_PER_SECOND);

    if let (Ok(ts_dt), Ok(now_dt)) = (
        OffsetDateTime::from_unix_timestamp(ts_secs),
        OffsetDateTime::from_unix_timestamp(now_secs),
    ) {
        let day_diff = now_dt
            .date()
            .to_julian_day()
            .saturating_sub(ts_dt.date().to_julian_day());
        return match day_diff {
            i32::MIN..=0 => SessionRecencyGroup::Today,
            1 => SessionRecencyGroup::Yesterday,
            2..=7 => SessionRecencyGroup::Previous7Days,
            _ => SessionRecencyGroup::Earlier,
        };
    }

    let delta = now_ms.saturating_sub(timestamp_ms);
    if delta < MS_PER_DAY {
        SessionRecencyGroup::Today
    } else if delta < 2 * MS_PER_DAY {
        SessionRecencyGroup::Yesterday
    } else if delta < 8 * MS_PER_DAY {
        SessionRecencyGroup::Previous7Days
    } else {
        SessionRecencyGroup::Earlier
    }
}

/// Group already-filtered session references into ordered non-empty recency buckets.
pub fn group_sessions_by_recency<'a>(
    sessions: &[&'a SessionListItem],
    now_ms: i64,
) -> Vec<(SessionRecencyGroup, Vec<&'a SessionListItem>)> {
    let mut today = Vec::new();
    let mut yesterday = Vec::new();
    let mut prev_7 = Vec::new();
    let mut earlier = Vec::new();

    for &item in sessions {
        match classify_session_recency(item.updated_at_ms, now_ms) {
            SessionRecencyGroup::Today => today.push(item),
            SessionRecencyGroup::Yesterday => yesterday.push(item),
            SessionRecencyGroup::Previous7Days => prev_7.push(item),
            SessionRecencyGroup::Earlier => earlier.push(item),
        }
    }

    let mut groups = Vec::with_capacity(4);
    for (kind, items) in [
        (SessionRecencyGroup::Today, today),
        (SessionRecencyGroup::Yesterday, yesterday),
        (SessionRecencyGroup::Previous7Days, prev_7),
        (SessionRecencyGroup::Earlier, earlier),
    ] {
        if !items.is_empty() {
            groups.push((kind, items));
        }
    }
    groups
}

/// Filter `sessions` by case-insensitive substring across title, model, session ID, and workspace
/// path, then group matching sessions into ordered [`SessionRecencyGroup`] buckets.
pub fn filter_and_group_sessions<'a>(
    sessions: &'a [SessionListItem],
    query: &str,
    now_ms: i64,
) -> Vec<(SessionRecencyGroup, Vec<&'a SessionListItem>)> {
    let needle = query.trim().to_ascii_lowercase();
    let matched: Vec<&'a SessionListItem> = if needle.is_empty() {
        sessions.iter().collect()
    } else {
        sessions
            .iter()
            .filter(|item| {
                item.title.to_ascii_lowercase().contains(&needle)
                    || item.model.to_ascii_lowercase().contains(&needle)
                    || item.id.to_string().to_ascii_lowercase().contains(&needle)
                    || item
                        .workspace_root
                        .as_ref()
                        .and_then(|p| p.to_str())
                        .is_some_and(|p| p.to_ascii_lowercase().contains(&needle))
            })
            .collect()
    };
    group_sessions_by_recency(&matched, now_ms)
}

const fn month_short_name(month: time::Month) -> &'static str {
    match month {
        time::Month::January => "Jan",
        time::Month::February => "Feb",
        time::Month::March => "Mar",
        time::Month::April => "Apr",
        time::Month::May => "May",
        time::Month::June => "Jun",
        time::Month::July => "Jul",
        time::Month::August => "Aug",
        time::Month::September => "Sep",
        time::Month::October => "Oct",
        time::Month::November => "Nov",
        time::Month::December => "Dec",
    }
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| i64::try_from(dur.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_session(
        title: &str,
        model: &str,
        workspace: Option<&str>,
        updated_at_ms: i64,
    ) -> SessionListItem {
        SessionListItem {
            id: SessionId::new(),
            title: title.to_owned(),
            model: model.to_owned(),
            provider: Some("anthropic".to_owned()),
            workspace_root: workspace.map(PathBuf::from),
            policy_mode: None,
            thinking_effort: None,
            created_at_ms: updated_at_ms,
            updated_at_ms,
            entry_count: 4,
        }
    }

    #[test]
    fn formats_relative_timestamps_across_ranges() {
        let now_ms = OffsetDateTime::from_unix_timestamp(1_781_524_800)
            .expect("valid test timestamp")
            .unix_timestamp()
            * MS_PER_SECOND;

        assert_eq!(format_relative_timestamp(now_ms, now_ms), "now");
        assert_eq!(format_relative_timestamp(now_ms + 10_000, now_ms), "now");
        assert_eq!(
            format_relative_timestamp(now_ms - 5 * MS_PER_MINUTE, now_ms),
            "5m"
        );
        assert_eq!(
            format_relative_timestamp(now_ms - 3 * MS_PER_HOUR, now_ms),
            "3h"
        );
        assert_eq!(
            format_relative_timestamp(now_ms - MS_PER_DAY - 1000, now_ms),
            "1d"
        );
        assert_eq!(
            format_relative_timestamp(now_ms - 4 * MS_PER_DAY, now_ms),
            "4d"
        );
        assert_eq!(
            format_relative_timestamp(now_ms - 14 * MS_PER_DAY, now_ms),
            "Jun 1"
        );
        let old_ms = 1_762_128_000 * MS_PER_SECOND;
        assert_eq!(format_relative_timestamp(old_ms, now_ms), "2025-11-03");
    }

    #[test]
    fn truncates_workspace_paths_with_home_collapse_and_unicode() {
        let home = PathBuf::from("/Users/alice");
        assert_eq!(
            truncate_workspace_path_with_home(&home, Some(&home), 32),
            "~"
        );
        assert_eq!(
            truncate_workspace_path_with_home(
                &PathBuf::from("/Users/alice/code/medal"),
                Some(&home),
                32
            ),
            "~/code/medal"
        );

        let long_path = PathBuf::from("/Users/alice/Documents/work/projects/rust/medal-desktop");
        let truncated = truncate_workspace_path_with_home(&long_path, Some(&home), 26);
        assert!(truncated.starts_with("~/…"));
        assert!(truncated.ends_with("medal-desktop"));
        assert!(truncated.chars().count() <= 26);

        let cjk_path = PathBuf::from("/Users/alice/项目代码/深度学习/核心推理引擎");
        let cjk_trunc = truncate_workspace_path_with_home(&cjk_path, Some(&home), 12);
        assert!(cjk_trunc.starts_with("~/…"));
        assert!(cjk_trunc.chars().count() <= 12);
    }

    #[test]
    fn filters_and_groups_sessions_by_recency() {
        let now_ms = 1_781_524_800 * MS_PER_SECOND;
        let sessions = vec![
            make_session(
                "Build GPUI sidebar",
                "anthropic/claude-sonnet-5-6",
                Some("/work/medal"),
                now_ms - 10 * MS_PER_MINUTE,
            ),
            make_session(
                "Tune SQLite index",
                "openai/gpt-6.3",
                Some("/work/store"),
                now_ms - MS_PER_DAY,
            ),
            make_session(
                "Audit sandbox policy",
                "claude-sonnet-5-6",
                Some("/work/medal"),
                now_ms - 4 * MS_PER_DAY,
            ),
            make_session(
                "Initial repo setup",
                "claude-sonnet-5-6",
                Some("/work/medal"),
                now_ms - 30 * MS_PER_DAY,
            ),
        ];

        let all_groups = filter_and_group_sessions(&sessions, "", now_ms);
        assert_eq!(all_groups.len(), 4);
        assert_eq!(all_groups[0].0, SessionRecencyGroup::Today);
        assert_eq!(all_groups[1].0, SessionRecencyGroup::Yesterday);
        assert_eq!(all_groups[2].0, SessionRecencyGroup::Previous7Days);
        assert_eq!(all_groups[3].0, SessionRecencyGroup::Earlier);

        let gpt_groups = filter_and_group_sessions(&sessions, "GPT-6.3", now_ms);
        assert_eq!(gpt_groups.len(), 1);
        assert_eq!(gpt_groups[0].0, SessionRecencyGroup::Yesterday);
        assert_eq!(gpt_groups[0].1[0].title, "Tune SQLite index");

        let medal_groups = filter_and_group_sessions(&sessions, "/work/medal", now_ms);
        assert_eq!(medal_groups.len(), 3);

        let full_id = sessions[0].id.to_string();
        let unique_suffix = &full_id[full_id.len() - 12..];
        let by_id = filter_and_group_sessions(&sessions, unique_suffix, now_ms);
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].1[0].title, "Build GPUI sidebar");
    }

    #[test]
    fn resolves_short_titles_and_workspace_chips() {
        let mut blank = make_session("   ", "anthropic/claude-sonnet-5-6", None, 0);
        let fallback = short_session_title(&blank);
        assert!(fallback.starts_with("Session "));
        assert_eq!(fallback.len(), "Session ".len() + 8);

        blank.title = "Custom Title".to_owned();
        assert_eq!(short_session_title(&blank), "Custom Title");

        let chips = workspace_chip_labels(&[
            PathBuf::from("/work/acme/api"),
            PathBuf::from("/work/nova/api"),
            PathBuf::from("/work/medal"),
        ]);
        assert_eq!(chips[0].1, "acme/api");
        assert_eq!(chips[1].1, "nova/api");
        assert_eq!(chips[2].1, "medal");
    }

    #[gpui::test]
    fn sidebar_actions_share_search_width_and_dispatch_distinct_events(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use crate::state::types::DesktopPreferences;

        let state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));
        let events = Rc::new(RefCell::new(Vec::new()));
        let captured = Rc::clone(&events);
        let (_, vcx) = cx.add_window_view(|_, cx| {
            let sidebar = SidebarView::new(state.clone(), cx);
            cx.subscribe(&cx.entity(), move |_, _, event: &SidebarEvent, _| {
                captured.borrow_mut().push(event.clone());
            })
            .detach();
            sidebar
        });
        for width in [metrics::SIDEBAR_DEFAULT_WIDTH, metrics::SIDEBAR_MIN_WIDTH] {
            state.update(vcx, |state, cx| state.set_sidebar_width(width, cx));
            vcx.run_until_parked();
            let chat = vcx.debug_bounds("sidebar-new-chat").unwrap();
            let folder = vcx.debug_bounds("sidebar-open-folder").unwrap();
            let search = vcx.debug_bounds("sidebar-search").unwrap();
            assert_eq!(chat.left(), search.left());
            assert_eq!(folder.right(), search.right());
            assert_eq!(chat.top(), folder.top());
            assert!((chat.size.width - folder.size.width).abs() <= px(1.));
            assert!(chat.right() < folder.left());
            events.borrow_mut().clear();
            for control in [chat, folder] {
                vcx.simulate_click(control.center(), gpui::Modifiers::none());
                vcx.run_until_parked();
            }
            assert_eq!(
                *events.borrow(),
                [SidebarEvent::NewSession, SidebarEvent::OpenWorkspaceFolder]
            );
        }
    }

    #[gpui::test]
    fn sidebar_live_search_and_inline_rename_emit_expected_events(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use crate::state::types::DesktopPreferences;

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let app_state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));
        let now_ms = current_unix_ms();
        let s1 = make_session(
            "Refactor titlebar",
            "claude-sonnet-5-6",
            Some("/work/medal"),
            now_ms,
        );
        let s1_id = s1.id;
        let s2 = make_session("Fix WAL lock", "gpt-6.3", Some("/work/store"), now_ms);

        app_state.update(cx, |state, cx| {
            state.set_sessions(vec![s1, s2], cx);
        });

        let events: Rc<RefCell<Vec<SidebarEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = events.clone();

        let (sidebar, cx) = cx.add_window_view(|_window, cx| {
            let view = SidebarView::new(app_state.clone(), cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &SidebarEvent, _cx| {
                events_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            view
        });
        cx.run_until_parked();

        let search_editor = sidebar.read_with(cx, |view, _cx| view.search_editor().clone());
        search_editor.update(cx, |ed, cx| ed.set_text("WAL", cx));
        cx.run_until_parked();

        app_state.read_with(cx, |state, _cx| {
            assert_eq!(state.session_search, "WAL");
            let filtered = state.filtered_sessions();
            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].title, "Fix WAL lock");
        });

        sidebar.update_in(cx, |view, window, cx| {
            view.begin_rename(s1_id, "Refactor titlebar", window, cx);
            if let Some(rename) = &view.renaming {
                rename
                    .editor
                    .update(cx, |ed, cx| ed.set_text("  Polished Titlebar  ", cx));
            }
            view.commit_rename(cx);
        });
        cx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[SidebarEvent::RenameSession {
                id: s1_id,
                title: "Polished Titlebar".to_owned(),
            }]
        );
    }

    #[test]
    fn project_grouping_pins_active_sorts_others_disambiguates_and_places_other_last() {
        let s_acme_old = make_session(
            "Old acme thread",
            "claude-sonnet-5-6",
            Some("/work/acme/api/"),
            1_000,
        );
        let s_acme_new = make_session(
            "New acme thread",
            "claude-sonnet-5-6",
            Some("/work/acme/api"),
            5_000,
        );
        let s_nova = make_session(
            "Nova thread",
            "claude-sonnet-5-6",
            Some("/work/nova/api"),
            9_000,
        );
        let s_legacy = make_session("Legacy thread", "claude-sonnet-5-6", None, 20_000);

        let sessions = [&s_acme_old, &s_acme_new, &s_nova, &s_legacy];
        let active_ws = Path::new("/work/empty-active");
        let recent = vec![
            PathBuf::from("/work/empty-active"),
            PathBuf::from("/work/recent-empty-a"),
            PathBuf::from("/work/recent-empty-b"),
        ];

        let groups = group_sessions_by_project(&sessions, Some(active_ws), &recent, false);
        let labels: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "empty-active",
                "nova/api",
                "acme/api",
                "recent-empty-a",
                "recent-empty-b",
                "Other",
            ]
        );

        // Active workspace is pinned first even with zero sessions.
        assert!(groups[0].is_active_workspace);
        assert_eq!(
            groups[0].workspace_root,
            Some(PathBuf::from("/work/empty-active"))
        );
        assert_eq!(groups[0].sessions, Vec::<&SessionListItem>::new());

        // Trailing slash normalized and sessions ordered descending by updated_at_ms.
        assert_eq!(groups[2].label, "acme/api");
        assert_eq!(groups[2].sessions.len(), 2);
        assert_eq!(groups[2].sessions[0].title, "New acme thread");
        assert_eq!(groups[2].sessions[1].title, "Old acme thread");
        assert_eq!(groups[2].latest_updated_at_ms, 5_000);

        // Legacy `workspace_root: None` placed LAST in "Other".
        assert_eq!(groups[5].workspace_root, None);
        assert_eq!(groups[5].label, "Other");
        assert_eq!(groups[5].sessions.len(), 1);

        // Without legacy sessions, "Other" group is omitted entirely.
        let no_legacy = [&s_acme_old, &s_nova];
        let groups_no_other = group_sessions_by_project(&no_legacy, Some(active_ws), &[], false);
        assert!(groups_no_other.iter().all(|g| g.workspace_root.is_some()));
    }

    #[test]
    fn search_filtering_hides_non_matching_groups_and_auto_expands_collapsed_matches() {
        let mut app = AppState::new(crate::state::types::DesktopPreferences::default());
        let ws_a = PathBuf::from("/work/acme/api");
        let ws_b = PathBuf::from("/work/nova/api");
        let _ = app.set_active_session_pure(ws_a.clone(), None);
        let _ = app.toggle_workspace_collapsed_pure(&ws_b);
        assert!(app.is_workspace_collapsed(&ws_b));

        app.sessions = vec![
            make_session(
                "Setup router",
                "claude-sonnet-5-6",
                Some("/work/acme/api"),
                1_000,
            ),
            make_session(
                "Fix billing webhook",
                "gpt-6.3",
                Some("/work/nova/api"),
                2_000,
            ),
        ];

        // Empty search shows both groups and keeps ws_b collapsed.
        let unfiltered = app.filtered_sessions();
        let groups_idle = group_sessions_by_project(
            &unfiltered,
            app.workspace_root(),
            &app.preferences.recent_workspaces,
            false,
        );
        assert_eq!(groups_idle.len(), 2);
        assert!(!is_project_group_collapsed(
            &groups_idle[0],
            &app.preferences.collapsed_workspaces,
            false,
            false
        ));
        assert!(is_project_group_collapsed(
            &groups_idle[1],
            &app.preferences.collapsed_workspaces,
            false,
            false
        ));

        // Searching "billing" matches only ws_b, hides ws_a, and auto-expands ws_b without
        // mutating persisted collapsed_workspaces.
        app.session_search = "billing".to_owned();
        let filtered = app.filtered_sessions();
        let groups_search = group_sessions_by_project(
            &filtered,
            app.workspace_root(),
            &app.preferences.recent_workspaces,
            true,
        );
        assert_eq!(groups_search.len(), 1);
        assert_eq!(groups_search[0].workspace_root, Some(ws_b.clone()));
        assert!(!is_project_group_collapsed(
            &groups_search[0],
            &app.preferences.collapsed_workspaces,
            false,
            true
        ));
        assert!(
            app.is_workspace_collapsed(&ws_b),
            "search auto-expand must not mutate persisted collapsed_workspaces"
        );

        // Searching by folder name ("nova") also matches across projects.
        app.session_search = "nova".to_owned();
        let by_folder = app.filtered_sessions();
        assert_eq!(by_folder.len(), 1);
        assert_eq!(by_folder[0].title, "Fix billing webhook");
    }

    #[gpui::test]
    fn clicking_session_emits_open_session_with_workspace_and_header_toggles_collapse(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui::Modifiers;

        use crate::state::types::DesktopPreferences;

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let app_state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));
        let ws_a = PathBuf::from("/work/alpha");
        let ws_b = PathBuf::from("/work/beta");
        let now_ms = current_unix_ms();

        let s_a = make_session(
            "Alpha thread",
            "claude-sonnet-5-6",
            Some("/work/alpha"),
            now_ms,
        );
        let s_b = make_session(
            "Beta thread",
            "claude-sonnet-5-6",
            Some("/work/beta"),
            now_ms - 1_000,
        );
        let s_b_id = s_b.id;

        app_state.update(cx, |state, cx| {
            let _ = state.set_active_session_pure(ws_a.clone(), None);
            state.set_sessions(vec![s_a, s_b], cx);
        });

        let events: Rc<RefCell<Vec<SidebarEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = events.clone();

        let (_sidebar, vcx) = cx.add_window_view(|_window, cx| {
            let view = SidebarView::new(app_state.clone(), cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &SidebarEvent, _cx| {
                events_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            view
        });
        vcx.run_until_parked();

        // Click session B row -> emits OpenSession { id: s_b_id, workspace: Some(ws_b) }.
        let row_bounds = vcx
            .debug_bounds("sidebar-session-row-1-0")
            .expect("rendered session B row bounds");
        vcx.simulate_click(row_bounds.center(), Modifiers::none());
        vcx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[SidebarEvent::OpenSession {
                id: s_b_id,
                workspace: Some(ws_b.clone()),
            }]
        );

        // Click project B `+` button -> emits NewSessionInWorkspace(ws_b) without collapsing.
        let new_btn_bounds = vcx
            .debug_bounds("sidebar-project-new-1")
            .expect("rendered project B new chat button bounds");
        vcx.simulate_click(new_btn_bounds.center(), Modifiers::none());
        vcx.run_until_parked();

        assert_eq!(events.borrow().len(), 2);
        assert_eq!(
            events.borrow()[1],
            SidebarEvent::NewSessionInWorkspace(ws_b.clone())
        );
        app_state.read_with(vcx, |state, _cx| {
            assert!(
                !state.is_workspace_collapsed(&ws_b),
                "clicking '+' must stop propagation and not collapse folder"
            );
        });

        // Click project B header -> collapses ws_b in AppState; clicking again expands it.
        let header_bounds = vcx
            .debug_bounds("sidebar-project-header-1")
            .expect("rendered project B header bounds");
        vcx.simulate_click(header_bounds.center(), Modifiers::none());
        vcx.run_until_parked();

        app_state.read_with(vcx, |state, _cx| {
            assert!(state.is_workspace_collapsed(&ws_b));
        });

        let header_bounds_after = vcx
            .debug_bounds("sidebar-project-header-1")
            .expect("rendered collapsed project B header bounds");
        vcx.simulate_click(header_bounds_after.center(), Modifiers::none());
        vcx.run_until_parked();

        app_state.read_with(vcx, |state, _cx| {
            assert!(!state.is_workspace_collapsed(&ws_b));
        });
    }
}
