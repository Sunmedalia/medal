//! Multi-workspace / multi-tab [`AppState`] GPUI entity and [`TabEntry`] metadata management.
//!
//! All state transitions are available as zero-GPU `*_pure` methods so tab switching, closing,
//! session filtering, and multi-tab badge aggregation can be verified deterministically in unit tests.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{App, AppContext as _, Context, Entity, Global, WindowId};
use medal_core::PolicyRule;
use medal_protocol::SessionId;

use crate::runtime::persistence::normalize_path_lexical;
use crate::runtime::protocol::{
    CatalogModelChoice, ConfigSnapshot, ProviderAuthSummary, SessionListItem, TabStatus,
};
use crate::state::SessionViewModel;
use crate::state::reducer::SessionModel;
use crate::state::types::{
    ActiveModal, DesktopPreferences, InspectorTab, SettingsSection, SidebarTab, TabId,
    TabMetaSnapshot, ThemePreference,
};
use crate::theme::metrics;

/// Maximum number of recent workspace paths retained in [`DesktopPreferences::recent_workspaces`].
const MAX_RECENT_WORKSPACES: usize = 20;

/// Entry tracked in [`WindowRegistry`] for an open Medal Desktop window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowRegistryEntry {
    /// GPUI window identifier.
    pub window_id: WindowId,
    /// Active persisted session ID currently displayed in this window, if any.
    pub session_id: Option<SessionId>,
    /// Workspace root directory bound to this window.
    pub workspace_root: PathBuf,
}

/// GPUI [`Global`] registry of open Medal Desktop windows.
///
/// Allows multi-window navigation (clicking a session in the sidebar or opening a workspace) to
/// focus an existing window owning that session instead of colliding with its write lock
/// (`SessionBusy`).
#[derive(Debug, Default, Clone)]
pub struct WindowRegistry {
    entries: Vec<WindowRegistryEntry>,
}

impl Global for WindowRegistry {}

impl WindowRegistry {
    /// Ensure a [`WindowRegistry`] global is initialized on the GPUI [`App`].
    pub fn init_global(cx: &mut App) {
        if cx.try_global::<Self>().is_none() {
            cx.set_global(Self::default());
        }
    }

    /// Register or update a window entry keyed by `window_id`.
    pub fn register(
        &mut self,
        window_id: WindowId,
        session_id: Option<SessionId>,
        workspace_root: PathBuf,
    ) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.window_id == window_id) {
            existing.session_id = session_id;
            existing.workspace_root = workspace_root;
        } else {
            self.entries.push(WindowRegistryEntry {
                window_id,
                session_id,
                workspace_root,
            });
        }
    }

    /// Update the active session (and optionally workspace root) for an existing window.
    pub fn update_session(
        &mut self,
        window_id: WindowId,
        session_id: Option<SessionId>,
        workspace_root: Option<PathBuf>,
    ) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.window_id == window_id) {
            existing.session_id = session_id;
            if let Some(ws) = workspace_root {
                existing.workspace_root = ws;
            }
        }
    }

    /// Remove a closed window from the registry.
    pub fn unregister(&mut self, window_id: WindowId) -> Option<WindowRegistryEntry> {
        let pos = self.entries.iter().position(|e| e.window_id == window_id)?;
        Some(self.entries.remove(pos))
    }

    /// Find an open window currently displaying `session_id`.
    pub fn find_window_by_session(&self, session_id: SessionId) -> Option<WindowId> {
        self.entries
            .iter()
            .find(|e| e.session_id == Some(session_id))
            .map(|e| e.window_id)
    }

    /// Find the first open window bound to `workspace_root`.
    pub fn find_window_by_workspace(&self, workspace_root: &Path) -> Option<WindowId> {
        self.entries
            .iter()
            .find(|e| e.workspace_root == workspace_root)
            .map(|e| e.window_id)
    }

    /// Borrow all currently registered open windows.
    pub fn entries(&self) -> &[WindowRegistryEntry] {
        &self.entries
    }

    /// Number of currently open tracked windows.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no windows are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Activate and bring to front the open GPUI window matching `window_id`, if it still exists.
    pub fn activate_window(window_id: WindowId, cx: &mut App) -> bool {
        let Some(handle) = cx
            .windows()
            .into_iter()
            .find(|handle| handle.window_id() == window_id)
        else {
            return false;
        };
        handle
            .update(cx, |_view, window, _cx| {
                window.activate_window();
            })
            .is_ok()
    }
}

/// Metadata and optional live GPUI entity handle for a single open workspace tab.
#[derive(Debug, Clone)]
pub struct TabEntry {
    /// Unique identifier for this workspace tab.
    pub id: TabId,
    /// Canonical workspace root directory bound to this tab.
    pub workspace_root: PathBuf,
    /// Active persisted session ID inside this tab, if opened.
    pub session_id: Option<SessionId>,
    /// Display title rendered on the tab strip (session title or workspace folder name).
    pub title: String,
    /// Explicit or derived session title (`None` until the session has a title).
    pub session_title: Option<String>,
    /// Active Git branch label, if detected.
    pub git_branch: Option<String>,
    /// Current high-level execution / attention indicator.
    pub status: TabStatus,
    /// Unread event badge count accumulated while this tab is inactive or unfocused.
    pub unread_count: usize,
    /// Number of pending human-in-the-loop approvals or questions waiting on this tab.
    pub attention_count: usize,
    /// Optional GPUI entity handle for this tab's [`SessionViewModel`] (present in live UI).
    pub session: Option<Entity<SessionViewModel>>,
}

impl TabEntry {
    /// Create a new [`TabEntry`] initialized with a derived workspace display name.
    pub fn new(
        id: TabId,
        workspace_root: PathBuf,
        session: Option<Entity<SessionViewModel>>,
    ) -> Self {
        let title = workspace_display_name(&workspace_root);
        Self {
            id,
            workspace_root,
            session_id: None,
            title,
            session_title: None,
            git_branch: None,
            status: TabStatus::Idle,
            unread_count: 0,
            attention_count: 0,
            session,
        }
    }

    /// Whether this tab is currently awaiting operator approval or input.
    pub const fn needs_attention(&self) -> bool {
        matches!(
            self.status,
            TabStatus::AwaitingApproval | TabStatus::AwaitingQuestion
        ) || self.attention_count > 0
    }
}

/// Root desktop application state GPUI entity managing tabs, panels, modals, catalog, and sessions.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct AppState {
    /// Open workspace tabs in tab-bar order.
    pub tabs: Vec<TabEntry>,
    /// Currently selected workspace tab, if any.
    pub active_tab: Option<TabId>,
    /// Whether the left workspace/session sidebar is open.
    pub sidebar_open: bool,
    /// Active mode selected inside the left sidebar (`Threads` or `Files`).
    pub sidebar_tab: SidebarTab,
    /// Whether the right inspector drawer is open.
    pub inspector_open: bool,
    /// Active tab selected inside the right inspector drawer.
    pub inspector_tab: InspectorTab,
    /// Active top-level modal overlay, if any.
    pub active_modal: Option<ActiveModal>,
    /// Selected category section inside the Settings split sheet.
    pub settings_section: SettingsSection,
    /// Persisted desktop preferences (`~/.medal/desktop.json`).
    pub preferences: DesktopPreferences,
    /// Monotonic counter incremented whenever [`Self::preferences`] changes, allowing shells to
    /// skip full `DesktopPreferences` equality diffs on unrelated `AppState` notifications.
    pub prefs_rev: u64,
    /// Cached sidebar session summaries loaded from the session store.
    pub sessions: Vec<SessionListItem>,
    /// Live search query filtering [`Self::sessions`] in the sidebar.
    pub session_search: String,
    /// Shared model catalog choices for the `Cmd+P` model picker and Settings modal.
    pub catalog_models: Arc<Vec<CatalogModelChoice>>,
    /// Cached sanitized provider credential summaries for Auth and Settings modals.
    pub auth_summaries: Vec<ProviderAuthSummary>,
    /// Cached static permission rules for the Settings modal.
    pub permission_rules: Vec<PolicyRule>,
    /// Latest live configuration snapshot from the active session bridge.
    pub config_snapshot: Option<ConfigSnapshot>,
    /// Whether the main desktop window currently has OS focus.
    pub window_focused: bool,
}

impl AppState {
    /// Create a new [`AppState`] initialized from persisted [`DesktopPreferences`].
    pub fn new(preferences: DesktopPreferences) -> Self {
        let sidebar_open = preferences.sidebar_visible;
        let sidebar_tab = preferences.active_sidebar_tab;
        let inspector_open = preferences.inspector_visible;
        let inspector_tab = preferences.active_inspector_tab;
        Self {
            tabs: Vec::new(),
            active_tab: None,
            sidebar_open,
            sidebar_tab,
            inspector_open,
            inspector_tab,
            active_modal: None,
            settings_section: SettingsSection::default(),
            preferences,
            prefs_rev: 0,
            sessions: Vec::new(),
            session_search: String::new(),
            catalog_models: Arc::new(Vec::new()),
            auth_summaries: Vec::new(),
            permission_rules: Vec::new(),
            config_snapshot: None,
            window_focused: true,
        }
    }

    /// Allocate [`AppState`] as a GPUI [`Entity`].
    pub fn create(preferences: DesktopPreferences, cx: &mut App) -> Entity<Self> {
        cx.new(|_cx| Self::new(preferences))
    }

    /// Open a new workspace tab with an attached [`SessionViewModel`] entity, activate it, and
    /// notify observers.
    pub fn open_tab(
        &mut self,
        workspace_root: PathBuf,
        session: Entity<SessionViewModel>,
        cx: &mut Context<Self>,
    ) -> TabId {
        let id = self.open_tab_pure(workspace_root, Some(session));
        cx.notify();
        id
    }

    /// Open a new workspace tab with an explicit pre-allocated [`TabId`] and [`SessionViewModel`].
    pub fn open_tab_with_id(
        &mut self,
        tab_id: TabId,
        workspace_root: PathBuf,
        session: Entity<SessionViewModel>,
        cx: &mut Context<Self>,
    ) -> TabId {
        let id = self.open_tab_with_id_pure(tab_id, workspace_root, Some(session));
        cx.notify();
        id
    }

    /// Pure version of [`Self::open_tab`], generating a fresh [`TabId`].
    pub fn open_tab_pure(
        &mut self,
        workspace_root: PathBuf,
        session: Option<Entity<SessionViewModel>>,
    ) -> TabId {
        let tab_id = TabId::new();
        self.open_tab_with_id_pure(tab_id, workspace_root, session)
    }

    /// Pure version of [`Self::open_tab_with_id`].
    pub fn open_tab_with_id_pure(
        &mut self,
        tab_id: TabId,
        workspace_root: PathBuf,
        session: Option<Entity<SessionViewModel>>,
    ) -> TabId {
        self.record_recent_workspace(workspace_root.clone());
        let entry = TabEntry::new(tab_id, workspace_root, session);
        self.tabs.push(entry);
        self.active_tab = Some(tab_id);
        tab_id
    }

    /// Close the tab identified by `tab_id`, falling back to an adjacent tab if it was active, and
    /// notify observers.
    pub fn close_tab(&mut self, tab_id: TabId, cx: &mut Context<Self>) -> Option<TabEntry> {
        let removed = self.close_tab_pure(tab_id);
        if removed.is_some() {
            cx.notify();
        }
        removed
    }

    /// Pure version of [`Self::close_tab`].
    pub fn close_tab_pure(&mut self, tab_id: TabId) -> Option<TabEntry> {
        let pos = self.tabs.iter().position(|t| t.id == tab_id)?;
        let removed = self.tabs.remove(pos);

        if self.active_tab == Some(tab_id) {
            if self.tabs.is_empty() {
                self.active_tab = None;
            } else {
                let next_idx = pos.min(self.tabs.len() - 1);
                let next_id = self.tabs[next_idx].id;
                self.tabs[next_idx].unread_count = 0;
                self.active_tab = Some(next_id);
            }
        }
        Some(removed)
    }

    /// Switch the active tab to `tab_id`, clearing its unread badge, and notify observers.
    pub fn switch_tab(&mut self, tab_id: TabId, cx: &mut Context<Self>) -> bool {
        let switched = self.switch_tab_pure(tab_id);
        if switched {
            cx.notify();
        }
        switched
    }

    /// Pure version of [`Self::switch_tab`].
    pub fn switch_tab_pure(&mut self, tab_id: TabId) -> bool {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return false;
        };
        tab.unread_count = 0;
        self.active_tab = Some(tab_id);
        true
    }

    /// Switch to the tab at 0-based `index` (e.g. `Cmd+1..9` maps to `0..8`) and notify observers.
    pub fn switch_tab_by_index(&mut self, index: usize, cx: &mut Context<Self>) -> Option<TabId> {
        let id = self.switch_tab_by_index_pure(index);
        if id.is_some() {
            cx.notify();
        }
        id
    }

    /// Pure version of [`Self::switch_tab_by_index`].
    pub fn switch_tab_by_index_pure(&mut self, index: usize) -> Option<TabId> {
        let id = self.tabs.get(index)?.id;
        self.switch_tab_pure(id).then_some(id)
    }

    /// Cycle to the next tab (wrapping around) and notify observers.
    pub fn switch_next_tab(&mut self, cx: &mut Context<Self>) -> Option<TabId> {
        let id = self.switch_next_tab_pure();
        if id.is_some() {
            cx.notify();
        }
        id
    }

    /// Pure version of [`Self::switch_next_tab`].
    pub fn switch_next_tab_pure(&mut self) -> Option<TabId> {
        if self.tabs.is_empty() {
            return None;
        }
        let next_idx = match self
            .active_tab
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
        {
            Some(pos) => (pos + 1) % self.tabs.len(),
            None => 0,
        };
        self.switch_tab_by_index_pure(next_idx)
    }

    /// Cycle to the previous tab (wrapping around) and notify observers.
    pub fn switch_prev_tab(&mut self, cx: &mut Context<Self>) -> Option<TabId> {
        let id = self.switch_prev_tab_pure();
        if id.is_some() {
            cx.notify();
        }
        id
    }

    /// Pure version of [`Self::switch_prev_tab`].
    pub fn switch_prev_tab_pure(&mut self) -> Option<TabId> {
        if self.tabs.is_empty() {
            return None;
        }
        let prev_idx = match self
            .active_tab
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
        {
            Some(0) | None => self.tabs.len() - 1,
            Some(pos) => pos - 1,
        };
        self.switch_tab_by_index_pure(prev_idx)
    }

    /// Borrow the currently active [`TabEntry`], if any.
    pub fn active_tab_entry(&self) -> Option<&TabEntry> {
        let active = self.active_tab?;
        self.tabs.iter().find(|t| t.id == active)
    }

    /// Mutably borrow the currently active [`TabEntry`], if any.
    pub fn active_tab_entry_mut(&mut self) -> Option<&mut TabEntry> {
        let active = self.active_tab?;
        self.tabs.iter_mut().find(|t| t.id == active)
    }

    /// Clone the [`Entity<SessionViewModel>`] of the currently active session/tab, if available.
    pub fn active_session(&self) -> Option<Entity<SessionViewModel>> {
        self.active_tab_entry()?.session.clone()
    }

    /// Bind the single active workspace session for this window (v2 single-session-per-window API)
    /// while keeping legacy `tabs`/`active_tab` fields synchronized.
    pub fn set_active_session(
        &mut self,
        workspace_root: PathBuf,
        session: Entity<SessionViewModel>,
        cx: &mut Context<Self>,
    ) -> TabId {
        let id = self.set_active_session_pure(workspace_root, Some(session));
        cx.notify();
        id
    }

    /// Pure version of [`Self::set_active_session`].
    pub fn set_active_session_pure(
        &mut self,
        workspace_root: PathBuf,
        session: Option<Entity<SessionViewModel>>,
    ) -> TabId {
        if !workspace_root.as_os_str().is_empty() {
            self.expand_workspace_pure(&workspace_root);
            self.record_recent_workspace(workspace_root.clone());
        }
        // Always mint a fresh TabId on workspace/session binding so child observers
        // (`SidebarView`, `TitlebarView`) re-subscribe to the new `SessionViewModel` and
        // `MainShell::handle_bridge_event` can reliably discard events from the prior runtime.
        let id = TabId::new();
        let entry = TabEntry::new(id, workspace_root, session);
        self.tabs.clear();
        self.tabs.push(entry);
        self.active_tab = Some(id);
        id
    }

    /// Return whether the sidebar folder group for `workspace` is currently collapsed.
    pub fn is_workspace_collapsed(&self, workspace: &Path) -> bool {
        !workspace.as_os_str().is_empty()
            && self
                .preferences
                .collapsed_workspaces
                .iter()
                .any(|existing| existing.as_path() == workspace)
    }

    /// Toggle whether the sidebar folder group for `workspace` is collapsed and notify observers.
    ///
    /// Returns `true` if `workspace` is now collapsed, or `false` if expanded.
    pub fn toggle_workspace_collapsed(&mut self, workspace: &Path, cx: &mut Context<Self>) -> bool {
        if workspace.as_os_str().is_empty() {
            return false;
        }
        let collapsed = self.toggle_workspace_collapsed_pure(workspace);
        cx.notify();
        collapsed
    }

    /// Pure version of [`Self::toggle_workspace_collapsed`].
    ///
    /// Returns `true` if `workspace` is now collapsed, or `false` if expanded.
    pub fn toggle_workspace_collapsed_pure(&mut self, workspace: &Path) -> bool {
        if workspace.as_os_str().is_empty() {
            return false;
        }
        let before = self.preferences.collapsed_workspaces.len();
        self.preferences
            .collapsed_workspaces
            .retain(|existing| existing.as_path() != workspace);
        if self.preferences.collapsed_workspaces.len() < before {
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
            false
        } else {
            let normalized = normalize_path_lexical(workspace.to_path_buf());
            self.preferences.collapsed_workspaces.push(normalized);
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
            true
        }
    }

    /// Ensure `workspace` is expanded by removing it from
    /// [`DesktopPreferences::collapsed_workspaces`].
    pub fn expand_workspace_pure(&mut self, workspace: &Path) {
        let before = self.preferences.collapsed_workspaces.len();
        self.preferences
            .collapsed_workspaces
            .retain(|existing| existing.as_path() != workspace);
        if self.preferences.collapsed_workspaces.len() != before {
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
        }
    }

    /// Return the workspace root bound to this window's active session, if any.
    pub fn workspace_root(&self) -> Option<&Path> {
        self.active_tab_entry()
            .map(|entry| entry.workspace_root.as_path())
    }

    /// Borrow a [`TabEntry`] by [`TabId`].
    pub fn tab(&self, tab_id: TabId) -> Option<&TabEntry> {
        self.tabs.iter().find(|t| t.id == tab_id)
    }

    /// Mutably borrow a [`TabEntry`] by [`TabId`].
    pub fn tab_mut(&mut self, tab_id: TabId) -> Option<&mut TabEntry> {
        self.tabs.iter_mut().find(|t| t.id == tab_id)
    }

    /// Find an open tab currently displaying `session_id`.
    pub fn find_tab_by_session(&self, session_id: SessionId) -> Option<TabId> {
        self.tabs
            .iter()
            .find(|t| t.session_id == Some(session_id))
            .map(|t| t.id)
    }

    /// Find the first open tab bound to `workspace_root`.
    pub fn find_tab_by_workspace(&self, workspace_root: &Path) -> Option<TabId> {
        self.tabs
            .iter()
            .find(|t| t.workspace_root == workspace_root)
            .map(|t| t.id)
    }

    /// Synchronize a tab's strip metadata, status dot, attention count, and unread badge from a
    /// lightweight [`TabMetaSnapshot`] (avoids cloning `SessionModel`), and notify observers.
    pub fn sync_tab_from_snapshot(
        &mut self,
        tab_id: TabId,
        snapshot: &TabMetaSnapshot,
        bump_unread: bool,
        cx: &mut Context<Self>,
    ) {
        if self.sync_tab_from_snapshot_pure(tab_id, snapshot, bump_unread) {
            cx.notify();
        }
    }

    /// Pure version of [`Self::sync_tab_from_snapshot`]. Returns `true` if `tab_id` was found.
    pub fn sync_tab_from_snapshot_pure(
        &mut self,
        tab_id: TabId,
        snapshot: &TabMetaSnapshot,
        bump_unread: bool,
    ) -> bool {
        let is_active_and_focused = self.active_tab == Some(tab_id) && self.window_focused;
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return false;
        };

        tab.session_id = snapshot.session_id;
        tab.workspace_root.clone_from(&snapshot.workspace_root);
        tab.title.clone_from(&snapshot.display_title);
        tab.session_title.clone_from(&snapshot.session_title);
        tab.git_branch.clone_from(&snapshot.git_branch);
        tab.status = snapshot.tab_status;
        tab.attention_count = snapshot.pending_attention_count;

        if bump_unread && !is_active_and_focused {
            tab.unread_count = tab.unread_count.saturating_add(1);
        }

        if let Some(session_id) = snapshot.session_id {
            let normalized = normalize_path_lexical(snapshot.workspace_root.clone());
            let prev = self
                .preferences
                .last_session_by_workspace
                .insert(normalized, session_id);
            if prev != Some(session_id) {
                self.prefs_rev = self.prefs_rev.wrapping_add(1);
            }
        }
        true
    }

    /// Synchronize a tab's strip metadata, status dot, attention count, and unread badge from its
    /// [`SessionModel`], and notify observers.
    pub fn sync_tab_from_model(
        &mut self,
        tab_id: TabId,
        model: &SessionModel,
        bump_unread: bool,
        cx: &mut Context<Self>,
    ) {
        if self.sync_tab_from_model_pure(tab_id, model, bump_unread) {
            cx.notify();
        }
    }

    /// Pure version of [`Self::sync_tab_from_model`]. Returns `true` if `tab_id` was found.
    pub fn sync_tab_from_model_pure(
        &mut self,
        tab_id: TabId,
        model: &SessionModel,
        bump_unread: bool,
    ) -> bool {
        let snapshot = model.tab_meta_snapshot();
        self.sync_tab_from_snapshot_pure(tab_id, &snapshot, bump_unread)
    }

    /// Directly update a tab's execution status, attention count, and optional unread increment.
    pub fn update_tab_status_pure(
        &mut self,
        tab_id: TabId,
        status: TabStatus,
        attention_count: usize,
        bump_unread: bool,
    ) -> bool {
        let is_active_and_focused = self.active_tab == Some(tab_id) && self.window_focused;
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return false;
        };
        tab.status = status;
        tab.attention_count = attention_count;
        if bump_unread && !is_active_and_focused {
            tab.unread_count = tab.unread_count.saturating_add(1);
        }
        true
    }

    /// Sum of unread event badges across all open tabs.
    pub fn total_unread_count(&self) -> usize {
        self.tabs
            .iter()
            .fold(0usize, |acc, tab| acc.saturating_add(tab.unread_count))
    }

    /// Sum of pending approval and question requests across all open tabs.
    pub fn total_attention_count(&self) -> usize {
        self.tabs
            .iter()
            .fold(0usize, |acc, tab| acc.saturating_add(tab.attention_count))
    }

    /// Combined badge count across all open tabs (pending attention requests + unread updates).
    pub fn total_badge_count(&self) -> usize {
        self.total_attention_count()
            .saturating_add(self.total_unread_count())
    }

    /// Count of open tabs currently awaiting human approval or input.
    pub fn tabs_needing_attention(&self) -> usize {
        self.tabs.iter().filter(|t| t.needs_attention()).count()
    }

    /// Count of open tabs with an actively running turn.
    pub fn running_tab_count(&self) -> usize {
        self.tabs
            .iter()
            .filter(|t| t.status == TabStatus::Running)
            .count()
    }

    /// Toggle the left sidebar visibility, syncing [`DesktopPreferences::sidebar_visible`].
    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.toggle_sidebar_pure();
        cx.notify();
    }

    /// Pure version of [`Self::toggle_sidebar`].
    pub fn toggle_sidebar_pure(&mut self) {
        self.set_sidebar_open_pure(!self.sidebar_open);
    }

    /// Set the left sidebar visibility, syncing [`DesktopPreferences::sidebar_visible`].
    pub fn set_sidebar_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.sidebar_open != open {
            self.set_sidebar_open_pure(open);
            cx.notify();
        }
    }

    /// Pure version of [`Self::set_sidebar_open`].
    pub fn set_sidebar_open_pure(&mut self, open: bool) {
        self.sidebar_open = open;
        if self.preferences.sidebar_visible != open {
            self.preferences.sidebar_visible = open;
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
        }
    }

    /// Switch the active left sidebar mode (`Threads` or `Files`), syncing
    /// [`DesktopPreferences::active_sidebar_tab`].
    pub fn set_sidebar_tab(&mut self, tab: SidebarTab, cx: &mut Context<Self>) {
        if self.sidebar_tab != tab {
            self.set_sidebar_tab_pure(tab);
            cx.notify();
        }
    }

    /// Pure version of [`Self::set_sidebar_tab`].
    pub fn set_sidebar_tab_pure(&mut self, tab: SidebarTab) {
        self.sidebar_tab = tab;
        if self.preferences.active_sidebar_tab != tab {
            self.preferences.active_sidebar_tab = tab;
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
        }
    }

    /// Toggle the right inspector drawer visibility, syncing [`DesktopPreferences::inspector_visible`].
    pub fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        self.toggle_inspector_pure();
        cx.notify();
    }

    /// Pure version of [`Self::toggle_inspector`].
    pub fn toggle_inspector_pure(&mut self) {
        self.set_inspector_open_pure(!self.inspector_open);
    }

    /// Set the right inspector drawer visibility, syncing [`DesktopPreferences::inspector_visible`].
    pub fn set_inspector_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.inspector_open != open {
            self.set_inspector_open_pure(open);
            cx.notify();
        }
    }

    /// Pure version of [`Self::set_inspector_open`].
    pub fn set_inspector_open_pure(&mut self, open: bool) {
        self.inspector_open = open;
        if self.preferences.inspector_visible != open {
            self.preferences.inspector_visible = open;
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
        }
    }

    /// Switch the active right inspector tab, syncing [`DesktopPreferences::active_inspector_tab`].
    pub fn set_inspector_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.inspector_tab != tab {
            self.set_inspector_tab_pure(tab);
            cx.notify();
        }
    }

    /// Pure version of [`Self::set_inspector_tab`].
    pub fn set_inspector_tab_pure(&mut self, tab: InspectorTab) {
        self.inspector_tab = tab;
        if self.preferences.active_inspector_tab != tab {
            self.preferences.active_inspector_tab = tab;
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
        }
    }

    /// Open a top-level modal overlay and notify observers.
    pub fn open_modal(&mut self, modal: ActiveModal, cx: &mut Context<Self>) {
        self.open_modal_pure(modal);
        cx.notify();
    }

    /// Pure version of [`Self::open_modal`].
    pub fn open_modal_pure(&mut self, modal: ActiveModal) {
        self.active_modal = Some(modal);
    }

    /// Dismiss the active top-level modal overlay, if any, and notify observers.
    pub fn close_modal(&mut self, cx: &mut Context<Self>) {
        if self.close_modal_pure() {
            cx.notify();
        }
    }

    /// Pure version of [`Self::close_modal`]. Returns `true` if a modal was open.
    pub fn close_modal_pure(&mut self) -> bool {
        self.active_modal.take().is_some()
    }

    /// Open the Settings modal directly on `section` and notify observers.
    pub fn open_settings(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        self.open_settings_pure(section);
        cx.notify();
    }

    /// Pure version of [`Self::open_settings`].
    pub fn open_settings_pure(&mut self, section: SettingsSection) {
        self.settings_section = section;
        self.active_modal = Some(ActiveModal::Settings);
    }

    /// Switch the selected category inside the Settings modal and notify observers.
    pub fn set_settings_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if self.settings_section != section {
            self.set_settings_section_pure(section);
            cx.notify();
        }
    }

    /// Pure version of [`Self::set_settings_section`].
    pub fn set_settings_section_pure(&mut self, section: SettingsSection) {
        self.settings_section = section;
    }

    /// Update the cached live [`ConfigSnapshot`] and notify observers.
    pub fn set_config_snapshot(&mut self, snapshot: ConfigSnapshot, cx: &mut Context<Self>) {
        self.set_config_snapshot_pure(snapshot);
        cx.notify();
    }

    /// Pure version of [`Self::set_config_snapshot`].
    pub fn set_config_snapshot_pure(&mut self, snapshot: ConfigSnapshot) {
        self.config_snapshot = Some(snapshot);
    }

    /// Toggle desktop notification delivery when the window is unfocused.
    pub fn set_notifications_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.notifications_enabled != enabled {
            self.set_notifications_enabled_pure(enabled);
            cx.notify();
        }
    }

    /// Pure version of [`Self::set_notifications_enabled`].
    pub fn set_notifications_enabled_pure(&mut self, enabled: bool) {
        if self.preferences.notifications_enabled != enabled {
            self.preferences.notifications_enabled = enabled;
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
        }
    }

    /// Update the left sidebar width (clamped to valid metrics bounds) and notify observers.
    pub fn set_sidebar_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = if width.is_finite() {
            width.clamp(metrics::SIDEBAR_MIN_WIDTH, metrics::SIDEBAR_MAX_WIDTH)
        } else {
            metrics::SIDEBAR_DEFAULT_WIDTH
        };
        if (self.preferences.sidebar_width - clamped).abs() > f32::EPSILON {
            self.preferences.sidebar_width = clamped;
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
            cx.notify();
        }
    }

    /// Update the right inspector drawer width (clamped to valid metrics bounds) and notify observers.
    pub fn set_inspector_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = if width.is_finite() {
            width.clamp(metrics::INSPECTOR_MIN_WIDTH, metrics::INSPECTOR_MAX_WIDTH)
        } else {
            metrics::INSPECTOR_DEFAULT_WIDTH
        };
        if (self.preferences.inspector_width - clamped).abs() > f32::EPSILON {
            self.preferences.inspector_width = clamped;
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
            cx.notify();
        }
    }

    /// Update the user's [`ThemePreference`] and notify observers.
    pub fn set_theme_preference(&mut self, theme: ThemePreference, cx: &mut Context<Self>) {
        if self.preferences.theme != theme {
            self.preferences.theme = theme;
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
            cx.notify();
        }
    }

    /// Return whether `qualified_id` (`provider_id/model_id`) is enabled in Settings for the
    /// composer model menu.
    pub fn is_model_enabled(&self, qualified_id: &str) -> bool {
        let trimmed = qualified_id.trim();
        !trimmed.is_empty()
            && self
                .preferences
                .enabled_models
                .iter()
                .any(|existing| existing == trimmed)
    }

    /// Toggle whether `qualified_id` is enabled in Settings and notify observers.
    ///
    /// Returns `true` if the model is now enabled, or `false` if disabled.
    pub fn toggle_model_enabled(&mut self, qualified_id: &str, cx: &mut Context<Self>) -> bool {
        let enabled = self.toggle_model_enabled_pure(qualified_id);
        cx.notify();
        enabled
    }

    /// Pure version of [`Self::toggle_model_enabled`].
    ///
    /// Returns `true` if the model is now enabled, or `false` if disabled.
    pub fn toggle_model_enabled_pure(&mut self, qualified_id: &str) -> bool {
        let trimmed = qualified_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let before = self.preferences.enabled_models.len();
        self.preferences
            .enabled_models
            .retain(|existing| existing != trimmed);
        if self.preferences.enabled_models.len() < before {
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
            false
        } else {
            self.preferences.enabled_models.push(trimmed.to_owned());
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
            true
        }
    }

    /// Explicitly enable or disable `qualified_id` in Settings and notify observers if changed.
    pub fn set_model_enabled(&mut self, qualified_id: &str, enabled: bool, cx: &mut Context<Self>) {
        if self.set_model_enabled_pure(qualified_id, enabled) {
            cx.notify();
        }
    }

    /// Pure version of [`Self::set_model_enabled`]. Returns `true` if the list changed.
    pub fn set_model_enabled_pure(&mut self, qualified_id: &str, enabled: bool) -> bool {
        let trimmed = qualified_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let already = self
            .preferences
            .enabled_models
            .iter()
            .any(|existing| existing == trimmed);
        if enabled == already {
            return false;
        }
        if enabled {
            self.preferences.enabled_models.push(trimmed.to_owned());
        } else {
            self.preferences
                .enabled_models
                .retain(|existing| existing != trimmed);
        }
        self.prefs_rev = self.prefs_rev.wrapping_add(1);
        true
    }

    /// Update whether the main window currently has OS focus.
    ///
    /// Regaining focus clears the unread badge on the currently active tab.
    pub fn set_window_focused(&mut self, focused: bool, cx: &mut Context<Self>) {
        if self.window_focused != focused {
            self.set_window_focused_pure(focused);
            cx.notify();
        }
    }

    /// Pure version of [`Self::set_window_focused`].
    pub fn set_window_focused_pure(&mut self, focused: bool) {
        self.window_focused = focused;
        if focused && let Some(tab) = self.active_tab_entry_mut() {
            tab.unread_count = 0;
        }
    }

    /// Whether desktop notifications should be emitted right now (window unfocused + user enabled).
    pub const fn should_notify_user(&self) -> bool {
        !self.window_focused && self.preferences.notifications_enabled
    }

    /// Record a workspace directory at the front of [`DesktopPreferences::recent_workspaces`],
    /// normalizing lexically (consistent with persistence without blocking on filesystem I/O),
    /// deduplicating existing entries, and capping the list length.
    pub fn record_recent_workspace(&mut self, path: PathBuf) {
        if path.as_os_str().is_empty() {
            return;
        }
        let normalized = normalize_path_lexical(path);
        let unchanged = self.preferences.recent_workspaces.first() == Some(&normalized);
        self.preferences
            .recent_workspaces
            .retain(|existing| *existing != normalized);
        self.preferences.recent_workspaces.insert(0, normalized);
        self.preferences
            .recent_workspaces
            .truncate(MAX_RECENT_WORKSPACES);
        if !unchanged {
            self.prefs_rev = self.prefs_rev.wrapping_add(1);
        }
    }

    /// Replace the cached sidebar session list and notify observers.
    pub fn set_sessions(&mut self, sessions: Vec<SessionListItem>, cx: &mut Context<Self>) {
        self.sessions = sessions;
        cx.notify();
    }

    /// Update the sidebar session search filter and notify observers.
    pub fn set_session_search(&mut self, query: String, cx: &mut Context<Self>) {
        if self.session_search != query {
            self.session_search = query;
            cx.notify();
        }
    }

    /// Return sidebar sessions matching [`Self::session_search`] (case-insensitive substring match
    /// across title, session ID, model ID, and workspace path).
    pub fn filtered_sessions(&self) -> Vec<&SessionListItem> {
        let needle = self.session_search.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return self.sessions.iter().collect();
        }
        self.sessions
            .iter()
            .filter(|item| {
                item.title.to_ascii_lowercase().contains(&needle)
                    || item.model.to_ascii_lowercase().contains(&needle)
                    || item.id.to_string().to_ascii_lowercase().contains(&needle)
                    || item
                        .workspace_root
                        .as_ref()
                        .is_some_and(|p| p.to_string_lossy().to_ascii_lowercase().contains(&needle))
            })
            .collect()
    }

    /// Update cached catalog models, saved provider auth summaries, and permission rules.
    pub fn set_catalog(
        &mut self,
        models: impl Into<Arc<Vec<CatalogModelChoice>>>,
        auth_summaries: Vec<ProviderAuthSummary>,
        permission_rules: Vec<PolicyRule>,
        cx: &mut Context<Self>,
    ) {
        self.set_catalog_pure(models, auth_summaries, permission_rules);
        cx.notify();
    }

    /// Pure version of [`Self::set_catalog`].
    pub fn set_catalog_pure(
        &mut self,
        models: impl Into<Arc<Vec<CatalogModelChoice>>>,
        auth_summaries: Vec<ProviderAuthSummary>,
        permission_rules: Vec<PolicyRule>,
    ) {
        self.catalog_models = models.into();
        self.auth_summaries = auth_summaries;
        self.permission_rules = permission_rules;
    }
}

fn workspace_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| "Workspace".to_owned(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use medal_protocol::{AgentEvent, ApprovalOptions, CapabilityKind, ToolCallId, TurnId};
    use serde_json::json;

    use super::*;
    use crate::runtime::protocol::BridgeEvent;
    use crate::state::reducer::apply_bridge_event_at;

    #[test]
    fn multi_tab_open_switch_cycle_and_close_fallback() {
        let mut app = AppState::new(DesktopPreferences::default());
        assert!(app.active_tab.is_none());

        let t1 = app.open_tab_pure(PathBuf::from("/work/alpha"), None);
        let t2 = app.open_tab_pure(PathBuf::from("/work/beta"), None);
        let t3 = app.open_tab_pure(PathBuf::from("/work/gamma"), None);

        assert_eq!(app.tabs.len(), 3);
        assert_eq!(app.active_tab, Some(t3));
        assert_eq!(app.tabs[0].title, "alpha");
        assert_eq!(app.tabs[1].title, "beta");
        assert_eq!(app.tabs[2].title, "gamma");
        assert_eq!(
            app.preferences.recent_workspaces,
            vec![
                PathBuf::from("/work/gamma"),
                PathBuf::from("/work/beta"),
                PathBuf::from("/work/alpha"),
            ]
        );

        // Next/prev cycling wraps cleanly
        assert_eq!(app.switch_next_tab_pure(), Some(t1));
        assert_eq!(app.active_tab, Some(t1));
        assert_eq!(app.switch_prev_tab_pure(), Some(t3));
        assert_eq!(app.active_tab, Some(t3));
        assert_eq!(app.switch_tab_by_index_pure(1), Some(t2));
        assert_eq!(app.active_tab, Some(t2));

        // Closing active middle tab selects right neighbor (t3)
        let closed = app.close_tab_pure(t2).expect("closed t2");
        assert_eq!(closed.id, t2);
        assert_eq!(app.active_tab, Some(t3));

        // Closing last tab falls back to left neighbor (t1)
        let _ = app.close_tab_pure(t3);
        assert_eq!(app.active_tab, Some(t1));

        // Closing final tab leaves active_tab = None
        let _ = app.close_tab_pure(t1);
        assert!(app.active_tab.is_none());
        assert!(app.tabs.is_empty());
    }

    #[test]
    fn multi_tab_badges_unread_attention_and_focus_clearing() {
        let mut app = AppState::new(DesktopPreferences::default());
        let t1 = app.open_tab_pure(PathBuf::from("/work/one"), None);
        let t2 = app.open_tab_pure(PathBuf::from("/work/two"), None);
        // t2 is active and window is focused
        assert_eq!(app.active_tab, Some(t2));

        // Simulate inactive tab t1 requesting approval
        let mut m1 = SessionModel::new(PathBuf::from("/work/one"));
        let turn_id = TurnId::new();
        let _ = apply_bridge_event_at(
            &mut m1,
            BridgeEvent::Agent(AgentEvent::ApprovalRequested {
                turn_id,
                call_id: ToolCallId::new("c1").unwrap(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "cargo test"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
                options: ApprovalOptions::default(),
            }),
            1_000,
        );
        assert!(app.sync_tab_from_model_pure(t1, &m1, true));

        // Active focused tab t2 gets an update -> does NOT increment unread
        assert!(app.update_tab_status_pure(t2, TabStatus::Running, 0, true));
        assert_eq!(app.tab(t1).map(|t| t.unread_count), Some(1));
        assert_eq!(app.tab(t1).map(|t| t.attention_count), Some(1));
        assert_eq!(app.tab(t2).map(|t| t.unread_count), Some(0));
        assert_eq!(app.tabs_needing_attention(), 1);
        assert_eq!(app.running_tab_count(), 1);
        assert_eq!(app.total_unread_count(), 1);
        assert_eq!(app.total_attention_count(), 1);
        assert_eq!(app.total_badge_count(), 2);

        // When window loses focus, even active tab accumulates unread and notifications arm
        app.set_window_focused_pure(false);
        assert!(app.should_notify_user());
        assert!(app.update_tab_status_pure(t2, TabStatus::Idle, 0, true));
        assert_eq!(app.tab(t2).map(|t| t.unread_count), Some(1));
        assert_eq!(app.total_unread_count(), 2);

        // Regaining focus clears active tab (t2) unread count, leaving inactive t1 unread intact
        app.set_window_focused_pure(true);
        assert!(!app.should_notify_user());
        assert_eq!(app.tab(t2).map(|t| t.unread_count), Some(0));
        assert_eq!(app.tab(t1).map(|t| t.unread_count), Some(1));

        // Switching to t1 clears t1 unread count
        assert!(app.switch_tab_pure(t1));
        assert_eq!(app.tab(t1).map(|t| t.unread_count), Some(0));
        assert_eq!(app.total_unread_count(), 0);
    }

    #[test]
    fn sidebar_inspector_modals_and_session_search_filtering() {
        let mut app = AppState::new(DesktopPreferences::default());
        assert!(app.sidebar_open);
        assert!(!app.inspector_open);

        app.toggle_sidebar_pure();
        assert!(!app.sidebar_open);
        assert!(!app.preferences.sidebar_visible);

        app.toggle_inspector_pure();
        assert!(app.inspector_open);
        assert!(app.preferences.inspector_visible);
        app.toggle_inspector_pure();
        assert!(!app.inspector_open);
        assert!(!app.preferences.inspector_visible);

        app.set_inspector_tab_pure(InspectorTab::Git);
        assert_eq!(app.inspector_tab, InspectorTab::Git);
        assert_eq!(app.preferences.active_inspector_tab, InspectorTab::Git);

        app.open_settings_pure(SettingsSection::Approver);
        assert_eq!(app.active_modal, Some(ActiveModal::Settings));
        assert_eq!(app.settings_section, SettingsSection::Approver);
        assert!(app.close_modal_pure());
        assert!(app.active_modal.is_none());

        app.open_modal_pure(ActiveModal::ModelPicker);
        assert_eq!(app.active_modal, Some(ActiveModal::ModelPicker));
        assert!(app.close_modal_pure());
        assert!(app.active_modal.is_none());

        app.sessions = vec![
            SessionListItem {
                id: SessionId::new(),
                title: "Refactor GPUI renderer".to_owned(),
                model: "claude-sonnet-4".to_owned(),
                provider: Some("anthropic".to_owned()),
                workspace_root: Some(PathBuf::from("/work/medal")),
                policy_mode: None,
                thinking_effort: None,
                created_at_ms: 100,
                updated_at_ms: 200,
                entry_count: 10,
            },
            SessionListItem {
                id: SessionId::new(),
                title: "Fix SQLite WAL".to_owned(),
                model: "gpt-6.3".to_owned(),
                provider: Some("openai".to_owned()),
                workspace_root: Some(PathBuf::from("/work/db")),
                policy_mode: None,
                thinking_effort: None,
                created_at_ms: 300,
                updated_at_ms: 400,
                entry_count: 5,
            },
        ];

        assert_eq!(app.filtered_sessions().len(), 2);
        app.session_search = "gpui".to_owned();
        assert_eq!(app.filtered_sessions().len(), 1);
        assert_eq!(app.filtered_sessions()[0].title, "Refactor GPUI renderer");

        app.session_search = "gpt-6.3".to_owned();
        assert_eq!(app.filtered_sessions().len(), 1);
        assert_eq!(app.filtered_sessions()[0].title, "Fix SQLite WAL");

        app.session_search = "/work/medal".to_owned();
        assert_eq!(app.filtered_sessions().len(), 1);
    }

    #[test]
    fn recent_workspaces_deduplicates_and_caps_at_limit() {
        let mut app = AppState::new(DesktopPreferences::default());
        for i in 0..25 {
            app.record_recent_workspace(PathBuf::from(format!("/work/repo-{i}")));
        }
        assert_eq!(
            app.preferences.recent_workspaces.len(),
            MAX_RECENT_WORKSPACES
        );
        assert_eq!(
            app.preferences.recent_workspaces[0],
            PathBuf::from("/work/repo-24")
        );

        // Re-recording an existing workspace moves it to the front without duplicating
        app.record_recent_workspace(PathBuf::from("/work/repo-10"));
        assert_eq!(
            app.preferences.recent_workspaces.len(),
            MAX_RECENT_WORKSPACES
        );
        assert_eq!(
            app.preferences.recent_workspaces[0],
            PathBuf::from("/work/repo-10")
        );
        assert_eq!(
            app.preferences
                .recent_workspaces
                .iter()
                .filter(|p| p.as_path() == Path::new("/work/repo-10"))
                .count(),
            1
        );
    }

    #[test]
    fn single_session_helpers_and_window_registry_track_open_windows() {
        let mut app = AppState::new(DesktopPreferences::default());
        assert!(app.workspace_root().is_none());

        let id1 = app.set_active_session_pure(PathBuf::from("/work/first"), None);
        assert_eq!(app.workspace_root(), Some(Path::new("/work/first")));
        assert_eq!(app.tabs.len(), 1);

        let id2 = app.set_active_session_pure(PathBuf::from("/work/second"), None);
        assert_ne!(id1, id2);
        assert_eq!(app.workspace_root(), Some(Path::new("/work/second")));
        assert_eq!(app.tabs.len(), 1);

        let mut reg = WindowRegistry::default();
        let w1 = WindowId::from(1u64);
        let w2 = WindowId::from(2u64);
        let s1 = SessionId::new();
        let s2 = SessionId::new();

        reg.register(w1, Some(s1), PathBuf::from("/work/alpha"));
        reg.register(w2, None, PathBuf::from("/work/beta"));
        assert_eq!(reg.len(), 2);
        assert_eq!(reg.find_window_by_session(s1), Some(w1));
        assert_eq!(
            reg.find_window_by_workspace(Path::new("/work/beta")),
            Some(w2)
        );

        reg.update_session(w2, Some(s2), None);
        assert_eq!(reg.find_window_by_session(s2), Some(w2));

        let removed = reg.unregister(w1).expect("remove w1");
        assert_eq!(removed.window_id, w1);
        assert_eq!(reg.find_window_by_session(s1), None);
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn workspace_collapse_toggle_and_auto_expand_on_active_session() {
        let mut app = AppState::new(DesktopPreferences::default());
        let ws_a = Path::new("/work/alpha");
        let ws_b = Path::new("/work/beta");

        assert!(!app.is_workspace_collapsed(ws_a));
        assert!(!app.toggle_workspace_collapsed_pure(Path::new("")));
        assert_eq!(app.preferences.collapsed_workspaces, Vec::<PathBuf>::new());

        // Collapse ws_a and verify trailing-slash equivalence.
        assert!(app.toggle_workspace_collapsed_pure(ws_a));
        assert!(app.is_workspace_collapsed(ws_a));
        assert!(app.is_workspace_collapsed(Path::new("/work/alpha/")));

        // Toggling again expands ws_a cleanly.
        assert!(!app.toggle_workspace_collapsed_pure(Path::new("/work/alpha/")));
        assert!(!app.is_workspace_collapsed(ws_a));
        assert_eq!(app.preferences.collapsed_workspaces, Vec::<PathBuf>::new());

        // Collapse both ws_a and ws_b; switching active session to ws_b auto-expands ws_b only.
        assert!(app.toggle_workspace_collapsed_pure(ws_a));
        assert!(app.toggle_workspace_collapsed_pure(ws_b));
        assert!(app.is_workspace_collapsed(ws_a));
        assert!(app.is_workspace_collapsed(ws_b));

        let _ = app.set_active_session_pure(ws_b.to_path_buf(), None);
        assert!(
            !app.is_workspace_collapsed(ws_b),
            "switching active session must auto-expand its workspace group"
        );
        assert!(
            app.is_workspace_collapsed(ws_a),
            "unrelated collapsed workspaces must remain collapsed"
        );
    }
}
