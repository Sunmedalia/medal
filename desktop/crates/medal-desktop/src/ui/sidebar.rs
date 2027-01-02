//! Collapsible left [`SidebarView`] hosting New Chat / New Window / Open Folder actions,
//! conditional recent workspace chips, live thread search, clean 1-line recency-grouped session
//! rows with hover actions, `SessionBusy` lock notices, and a single Settings footer.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    AppContext as _, ClickEvent, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use medal_protocol::SessionId;
use time::OffsetDateTime;

use crate::runtime::protocol::SessionListItem;
use crate::state::app_state::AppState;
use crate::state::types::{SettingsSection, TabId};
use crate::theme::{MedalTheme, metrics};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome,
};
use crate::ui::titlebar::{render_folder_glyph, truncate_label};

/// Maximum resizable width of the left sidebar (`200–380px`).
pub const SIDEBAR_RESIZE_MAX_WIDTH: f32 = 380.0;
/// Maximum number of recent workspace quick-switch chips rendered when multiple workspaces exist.
const MAX_VISIBLE_RECENT_WORKSPACES: usize = 6;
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
    /// Open a new Medal Desktop window (`Cmd+Shift+N`).
    NewWindow,
    /// Open or focus an existing persisted session by [`SessionId`].
    OpenSession(SessionId),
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
    /// Switch the current window to a workspace from recent workspaces history.
    SelectRecentWorkspace(PathBuf),
    /// Refresh the persisted session list from disk.
    RefreshSessions,
    /// Open the desktop settings sheet directly on `section`.
    OpenSettings(SettingsSection),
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

    fn render_action_row(theme: &MedalTheme, cx: &Context<Self>) -> Div {
        let new_chat_btn = div()
            .id("sidebar-new-chat")
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(30.0))
            .px(px(10.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.accent_subtle)
            .border_1()
            .border_color(theme.accent_border)
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.accent)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover({
                let hover_bg = theme.accent.opacity(0.22);
                move |s| s.bg(hover_bg)
            })
            .active({
                let active_bg = theme.accent.opacity(0.30);
                move |s| s.bg(active_bg)
            })
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(SidebarEvent::NewSession);
            }))
            .child(div().font_weight(FontWeight::BOLD).child("+"))
            .child("New Chat");

        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let text_primary = theme.text_primary;

        let new_window_btn = div()
            .id("sidebar-new-window")
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(30.0))
            .rounded(MedalTheme::radius_md())
            .text_color(theme.text_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(SidebarEvent::NewWindow);
            }))
            .child(render_new_window_glyph(theme));

        let open_folder_btn = div()
            .id("sidebar-open-folder")
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(30.0))
            .rounded(MedalTheme::radius_md())
            .text_color(theme.text_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(SidebarEvent::OpenWorkspaceFolder);
            }))
            .child(render_folder_glyph(theme));

        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(MedalTheme::space_3())
            .pt(px(10.0))
            .pb(MedalTheme::space_2())
            .child(new_chat_btn)
            .child(new_window_btn)
            .child(open_folder_btn)
    }

    fn render_recent_workspaces(
        recent_workspaces: &[PathBuf],
        active_workspace: Option<&Path>,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if recent_workspaces.len() <= 1 {
            return None;
        }

        let visible: Vec<PathBuf> = recent_workspaces
            .iter()
            .take(MAX_VISIBLE_RECENT_WORKSPACES)
            .cloned()
            .collect();
        let labeled = workspace_chip_labels(&visible);

        let mut chips_row = div()
            .flex()
            .flex_wrap()
            .gap(px(4.0))
            .px(MedalTheme::space_3())
            .pb(MedalTheme::space_2());

        for (idx, (path, label)) in labeled.into_iter().enumerate() {
            let is_active = active_workspace.is_some_and(|ws| ws == path.as_path());
            let chip_id = SharedString::from(format!("sidebar-recent-ws-{idx}"));
            let display = truncate_label(&label, 18);
            let chip =
                chrome::interactive_pill(chip_id, display, BadgeTone::Accent, is_active, theme)
                    .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                        cx.emit(SidebarEvent::SelectRecentWorkspace(path.clone()));
                    }));
            chips_row = chips_row.child(chip);
        }

        Some(chips_row)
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
            .child(div().flex_1().min_w_0().child(self.search_editor.clone()))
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

    fn render_session_row(
        &self,
        item: &SessionListItem,
        is_active: bool,
        now_ms: i64,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let session_id = item.id;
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

        let bg = if is_active {
            theme.bg_surface_active
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let hover_bg = if is_active {
            theme.bg_surface_active
        } else {
            theme.bg_surface_hover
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
            .h(px(32.0))
            .px(px(10.0))
            .rounded(MedalTheme::radius_md())
            .bg(bg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.cancel_rename(cx);
                cx.emit(SidebarEvent::OpenSession(session_id));
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(MedalTheme::text_sm())
                    .font_weight(if is_active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if is_active {
                        theme.text_primary
                    } else {
                        theme.text_secondary
                    })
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

        div().px(MedalTheme::space_2()).child(row)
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

        div().px(MedalTheme::space_2()).child(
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
        filtered_sessions: &[SessionListItem],
        has_any_sessions: bool,
        active_session_id: Option<SessionId>,
        now_ms: i64,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let filtered_refs: Vec<&SessionListItem> = filtered_sessions.iter().collect();
        let grouped = group_sessions_by_recency(&filtered_refs, now_ms);

        let mut list_container = div()
            .id("sidebar-session-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(1.0))
            .py(MedalTheme::space_1())
            .overflow_y_scroll();

        if grouped.is_empty() {
            if has_any_sessions {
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
            for (group, items) in grouped {
                list_container = list_container.child(
                    div()
                        .px(px(12.0))
                        .pt(px(10.0))
                        .pb(px(3.0))
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_muted)
                        .child(group.label()),
                );
                for item in items {
                    let is_active = active_session_id == Some(item.id);
                    list_container = list_container
                        .child(self.render_session_row(item, is_active, now_ms, theme, cx));
                }
            }
        }

        list_container
    }
}

impl Render for SidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let now_ms = current_unix_ms();

        let (
            sidebar_width,
            recent_workspaces,
            active_workspace,
            active_session_id,
            has_any_sessions,
            search_query,
            filtered_sessions,
            active_session_entity,
        ) = {
            let state = self.app_state.read(cx);
            let active_tab = state.active_tab_entry();
            let filtered: Vec<SessionListItem> =
                state.filtered_sessions().into_iter().cloned().collect();
            (
                state
                    .preferences
                    .sidebar_width
                    .clamp(metrics::SIDEBAR_MIN_WIDTH, SIDEBAR_RESIZE_MAX_WIDTH),
                state.preferences.recent_workspaces.clone(),
                active_tab.map(|t| t.workspace_root.clone()),
                active_tab.and_then(|t| t.session_id),
                !state.sessions.is_empty(),
                state.session_search.clone(),
                filtered,
                state.active_session(),
            )
        };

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
                .map(|msg| Self::render_session_busy_banner(msg, false, &theme, cx))
        };

        let list_container = self.render_session_list(
            &filtered_sessions,
            has_any_sessions,
            active_session_id,
            now_ms,
            &theme,
            cx,
        );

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
            .child(Self::render_action_row(&theme, cx))
            .children(Self::render_recent_workspaces(
                &recent_workspaces,
                active_workspace.as_deref(),
                &theme,
                cx,
            ))
            .child(self.render_search_box(!search_query.trim().is_empty(), &theme, cx))
            .children(busy_banner)
            .child(chrome::divider(&theme))
            .child(list_container)
            .child(Self::render_footer(provider_ready, &theme, cx))
    }
}

/// Small geometric double-window icon for opening a new Medal window.
fn render_new_window_glyph(theme: &MedalTheme) -> Div {
    div()
        .relative()
        .w(px(13.0))
        .h(px(11.0))
        .child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .w(px(9.0))
                .h(px(8.0))
                .rounded(px(2.0))
                .border_1()
                .border_color(theme.text_muted),
        )
        .child(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .w(px(9.0))
                .h(px(8.0))
                .rounded(px(2.0))
                .bg(theme.bg_sidebar)
                .border_1()
                .border_color(theme.text_secondary),
        )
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

/// Format concise labels for recent workspace quick-switch chips, disambiguating duplicate names.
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
}
