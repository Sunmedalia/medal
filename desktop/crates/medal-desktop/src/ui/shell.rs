//! Root bare-GPUI [`MainShell`] workbench view, macOS menu/shortcut actions, per-tab
//! [`SessionBridgeHandle`] event pumps, and full Wave 1–3 coordination.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyBinding, KeyDownEvent, Menu, MenuItem, OsAction, ParentElement as _,
    PathPromptOptions, Render, StatefulInteractiveElement as _, Styled as _, Subscription,
    SystemMenuType, Task, Window, WindowBounds, div, px,
};
use medal_protocol::{AgentEvent, ApprovalDecision, PolicyMode, SessionId};

use crate::macos_notify;
use crate::runtime::TokioRuntime;
use crate::runtime::bridge::{SessionBridgeHandle, spawn_session_bridge};
use crate::runtime::persistence::{default_preferences_path, save_preferences};
use crate::runtime::protocol::{AttachmentDraft, BridgeEvent, UiCommand};
use crate::runtime::session_store::{DesktopSessionStore, ExportFormat, SessionStoreError};
use crate::runtime::workspace_index::WorkspaceIndexHandle;
use crate::state::types::{
    ActiveModal, ConfirmAction, DesktopPreferences, DesktopTranscriptItem, InspectorTab, TabId,
    ThemePreference, WindowGeometry,
};
use crate::state::{AppState, SessionViewModel};
use crate::theme::MedalTheme;
use crate::ui::approval_card::{ApprovalCardEvent, ApprovalCardView};
use crate::ui::chat::{ChatView, ChatViewEvent};
use crate::ui::composer::{ComposerEvent, ComposerView};
use crate::ui::inspector::{InspectorEvent, InspectorView};
use crate::ui::modals::{ModalEvent, ModalHostView};
use crate::ui::primitives::{ButtonSize, ButtonVariant, chrome};
use crate::ui::question_card::{QuestionCardEvent, QuestionCardView};
use crate::ui::sidebar::{SidebarEvent, SidebarView};
use crate::ui::tabbar::{TabbarEvent, TabbarView};
use crate::ui::titlebar::{TitlebarEvent, TitlebarView, next_policy_mode, next_theme_preference};

/// Maximum number of persisted sidebar sessions fetched per workspace refresh.
const SIDEBAR_SESSION_LIMIT: usize = 200;
/// Timeout applied when draining all active session bridges during application quit.
const QUIT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum number of in-flight closing session bridges retained for graceful app quit.
const MAX_TRACKED_CLOSING_BRIDGES: usize = 64;

/// Zero-`unsafe` GPUI action types backing macOS menu bar items and workbench keybindings.
pub mod actions {
    use gpui::Action;

    macro_rules! define_unit_action {
        ($(#[$meta:meta])* $vis:vis struct $name:ident, $full_name:literal) => {
            $(#[$meta])*
            #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
            $vis struct $name;

            impl Action for $name {
                fn boxed_clone(&self) -> Box<dyn Action> {
                    Box::new(*self)
                }

                fn partial_eq(&self, action: &dyn Action) -> bool {
                    action.as_any().downcast_ref::<Self>().is_some()
                }

                fn name(&self) -> &'static str {
                    $full_name
                }

                fn name_for_type() -> &'static str
                where
                    Self: Sized,
                {
                    $full_name
                }

                fn build(
                    _value: serde_json::Value,
                ) -> gpui::Result<Box<dyn Action>>
                where
                    Self: Sized,
                {
                    Ok(Box::new(Self))
                }
            }
        };
    }

    define_unit_action!(
        /// Quit the Medal Desktop application (`Cmd+Q`).
        pub struct Quit,
        "medal::Quit"
    );
    define_unit_action!(
        /// Open a new tab in the active workspace (`Cmd+N`).
        pub struct NewTab,
        "medal::NewTab"
    );
    define_unit_action!(
        /// Close the active workspace tab (`Cmd+W`).
        pub struct CloseTab,
        "medal::CloseTab"
    );
    define_unit_action!(
        /// Open the native folder picker to open a workspace directory (`Cmd+O`).
        pub struct OpenWorkspace,
        "medal::OpenWorkspace"
    );
    define_unit_action!(
        /// Open the fuzzy model and reasoning effort picker (`Cmd+P`).
        pub struct OpenModelPicker,
        "medal::OpenModelPicker"
    );
    define_unit_action!(
        /// Toggle visibility of the left workspace/session sidebar (`Cmd+B`).
        pub struct ToggleSidebar,
        "medal::ToggleSidebar"
    );
    define_unit_action!(
        /// Toggle visibility of the right inspector drawer (`Cmd+I`).
        pub struct ToggleInspector,
        "medal::ToggleInspector"
    );
    define_unit_action!(
        /// Open the desktop settings modal (`Cmd+,`).
        pub struct OpenSettings,
        "medal::OpenSettings"
    );
    define_unit_action!(
        /// Reveal and focus the sidebar session search field (`Cmd+Shift+F`).
        pub struct FocusSidebarSearch,
        "medal::FocusSidebarSearch"
    );
    define_unit_action!(
        /// Cycle the active session's policy mode (`Shift+Tab`).
        pub struct CyclePolicyMode,
        "medal::CyclePolicyMode"
    );
    define_unit_action!(
        /// Native OS Edit -> Undo menu action.
        pub struct EditUndo,
        "medal::EditUndo"
    );
    define_unit_action!(
        /// Native OS Edit -> Redo menu action.
        pub struct EditRedo,
        "medal::EditRedo"
    );
    define_unit_action!(
        /// Native OS Edit -> Cut menu action.
        pub struct EditCut,
        "medal::EditCut"
    );
    define_unit_action!(
        /// Native OS Edit -> Copy menu action.
        pub struct EditCopy,
        "medal::EditCopy"
    );
    define_unit_action!(
        /// Native OS Edit -> Paste menu action.
        pub struct EditPaste,
        "medal::EditPaste"
    );
    define_unit_action!(
        /// Native OS Edit -> Select All menu action.
        pub struct EditSelectAll,
        "medal::EditSelectAll"
    );
}

/// Register the native macOS menu bar (`Medal`, `File`, `Edit`, `View`) and standard shortcuts.
///
/// Native text editing shortcuts (`Cmd+X/C/V/A/Z`) are scoped to `"NativeOsPanel"` so macOS
/// file/save sheets work natively while [`crate::ui::primitives::TextEditor`] handles editing
/// keystrokes directly inside GPUI windows without interference.
pub fn register_app_menus_and_keybindings(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-q", actions::Quit, None),
        KeyBinding::new("cmd-n", actions::NewTab, None),
        KeyBinding::new("cmd-w", actions::CloseTab, None),
        KeyBinding::new("cmd-o", actions::OpenWorkspace, None),
        KeyBinding::new("cmd-p", actions::OpenModelPicker, None),
        KeyBinding::new("cmd-b", actions::ToggleSidebar, None),
        KeyBinding::new("cmd-i", actions::ToggleInspector, None),
        KeyBinding::new("cmd-,", actions::OpenSettings, None),
        KeyBinding::new("cmd-shift-f", actions::FocusSidebarSearch, None),
        KeyBinding::new("cmd-z", actions::EditUndo, Some("NativeOsPanel")),
        KeyBinding::new("cmd-shift-z", actions::EditRedo, Some("NativeOsPanel")),
        KeyBinding::new("cmd-x", actions::EditCut, Some("NativeOsPanel")),
        KeyBinding::new("cmd-c", actions::EditCopy, Some("NativeOsPanel")),
        KeyBinding::new("cmd-v", actions::EditPaste, Some("NativeOsPanel")),
        KeyBinding::new("cmd-a", actions::EditSelectAll, Some("NativeOsPanel")),
    ]);

    cx.set_menus(vec![
        Menu {
            name: "Medal".into(),
            items: vec![
                MenuItem::action("Settings...", actions::OpenSettings),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Quit Medal", actions::Quit),
            ],
        },
        Menu {
            name: "File".into(),
            items: vec![
                MenuItem::action("New Tab", actions::NewTab),
                MenuItem::action("Open Workspace...", actions::OpenWorkspace),
                MenuItem::separator(),
                MenuItem::action("Close Tab", actions::CloseTab),
            ],
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::os_action("Undo", actions::EditUndo, OsAction::Undo),
                MenuItem::os_action("Redo", actions::EditRedo, OsAction::Redo),
                MenuItem::separator(),
                MenuItem::os_action("Cut", actions::EditCut, OsAction::Cut),
                MenuItem::os_action("Copy", actions::EditCopy, OsAction::Copy),
                MenuItem::os_action("Paste", actions::EditPaste, OsAction::Paste),
                MenuItem::os_action("Select All", actions::EditSelectAll, OsAction::SelectAll),
                MenuItem::separator(),
                MenuItem::action("Find Sessions", actions::FocusSidebarSearch),
            ],
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Toggle Sidebar", actions::ToggleSidebar),
                MenuItem::action("Toggle Inspector", actions::ToggleInspector),
                MenuItem::separator(),
                MenuItem::action("Switch Model...", actions::OpenModelPicker),
                MenuItem::action("Cycle Policy Mode", actions::CyclePolicyMode),
            ],
        },
    ]);
}

type BridgeFactoryFn = Rc<dyn Fn(&TokioRuntime, PathBuf, Option<SessionId>) -> SessionBridgeHandle>;

/// Per-tab runtime handles owned by [`MainShell`].
struct TabRuntime {
    bridge: SessionBridgeHandle,
    workspace_index: Option<WorkspaceIndexHandle>,
    busy_banner: Option<(SessionId, String)>,
    _pump_task: Task<()>,
    _index_ready_task: Option<Task<()>>,
}

/// Root GPUI entity assembling the complete Medal Desktop macOS workbench.
pub struct MainShell {
    tokio_runtime: Option<TokioRuntime>,
    bridge_factory: BridgeFactoryFn,
    session_store: Option<DesktopSessionStore>,
    preferences_path: Option<PathBuf>,
    fallback_workspace: PathBuf,
    app_state: Entity<AppState>,
    runtimes: HashMap<TabId, TabRuntime>,
    closing_bridges: Vec<SessionBridgeHandle>,
    theme: MedalTheme,
    focus_handle: FocusHandle,

    titlebar: Entity<TitlebarView>,
    tabbar: Entity<TabbarView>,
    sidebar: Entity<SidebarView>,
    chat: Entity<ChatView>,
    approval_card: Entity<ApprovalCardView>,
    question_card: Entity<QuestionCardView>,
    composer: Entity<ComposerView>,
    inspector: Entity<InspectorView>,
    modal_host: Entity<ModalHostView>,

    _subscriptions: Vec<Subscription>,
    session_refresh_task: Option<Task<()>>,
}

impl fmt::Debug for MainShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MainShell")
            .field("open_runtimes", &self.runtimes.len())
            .field("closing_bridges", &self.closing_bridges.len())
            .field("fallback_workspace", &self.fallback_workspace)
            .field("has_session_store", &self.session_store.is_some())
            .field("has_preferences_path", &self.preferences_path.is_some())
            .field("refreshing_sessions", &self.session_refresh_task.is_some())
            .field("theme_is_dark", &self.theme.is_dark)
            .finish_non_exhaustive()
    }
}

impl Drop for MainShell {
    fn drop(&mut self) {
        self.shutdown_all_tabs();
    }
}

impl Focusable for MainShell {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MainShell {
    /// Construct the production [`MainShell`] wired to `~/.medal/desktop.json`,
    /// `~/.medal/sessions`, and [`spawn_session_bridge`].
    pub fn new(
        preferences: DesktopPreferences,
        initial_workspace: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pref_path = default_preferences_path();
        let preferences_path = pref_path.is_absolute().then_some(pref_path);
        Self::new_internal(
            preferences,
            initial_workspace,
            Rc::new(spawn_session_bridge),
            Some(DesktopSessionStore::default_store()),
            preferences_path,
            window,
            cx,
        )
    }

    /// Construct an offline-testable [`MainShell`] using an injected session bridge factory
    /// (such as [`crate::runtime::bridge::spawn_session_bridge_with_launch`] backed by a mock
    /// `ModelProvider`).
    ///
    /// By default, disk preference saving and default `~/.medal/sessions` scanning are disabled
    /// so tests never touch user home state unless explicitly opted in via
    /// [`Self::with_session_store`] or [`Self::with_preferences_path`].
    pub fn new_with_bridge_factory<F>(
        preferences: DesktopPreferences,
        initial_workspace: PathBuf,
        bridge_factory: F,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self
    where
        F: Fn(&TokioRuntime, PathBuf, Option<SessionId>) -> SessionBridgeHandle + 'static,
    {
        Self::new_internal(
            preferences,
            initial_workspace,
            Rc::new(bridge_factory),
            None,
            None,
            window,
            cx,
        )
    }

    /// Attach a custom [`DesktopSessionStore`] (for example backed by a temporary test directory).
    #[must_use]
    pub fn with_session_store(mut self, store: DesktopSessionStore) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Override the JSON file path used when persisting [`DesktopPreferences`].
    #[must_use]
    pub fn with_preferences_path(mut self, path: Option<PathBuf>) -> Self {
        self.preferences_path = path;
        self
    }

    #[allow(clippy::too_many_lines)]
    fn new_internal(
        preferences: DesktopPreferences,
        initial_workspace: PathBuf,
        bridge_factory: BridgeFactoryFn,
        session_store: Option<DesktopSessionStore>,
        preferences_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tokio_runtime = resolve_tokio_runtime(cx);

        let initial_theme = MedalTheme::resolve(preferences.theme, window.appearance());
        cx.set_global(initial_theme);

        let canonical_ws = canonicalize_or_keep(initial_workspace);
        let initial_inspector_tab = preferences.active_inspector_tab;
        let initial_inspector_width = preferences.inspector_width;

        let app_state = cx.new(|_cx| {
            let mut state = AppState::new(preferences);
            state.window_focused = window.is_window_active();
            state
        });

        let initial_tab_id = TabId::new();
        let initial_session =
            cx.new(|_cx| SessionViewModel::new(initial_tab_id, canonical_ws.clone()));
        app_state.update(cx, |state, cx| {
            state.open_tab_with_id(
                initial_tab_id,
                canonical_ws.clone(),
                initial_session.clone(),
                cx,
            );
        });

        let (initial_runtime, initial_index_handle) = match &tokio_runtime {
            Some(rt) => {
                let (runtime, index) = Self::spawn_tab_runtime(
                    initial_tab_id,
                    &canonical_ws,
                    None,
                    rt,
                    &bridge_factory,
                    cx,
                );
                (Some(runtime), index)
            }
            None => (None, None),
        };

        let titlebar = cx.new(|cx| TitlebarView::new(app_state.clone(), cx));
        let tabbar = cx.new(|cx| TabbarView::new(app_state.clone(), cx));
        let sidebar = cx.new(|cx| SidebarView::new(app_state.clone(), cx));
        let chat = cx.new(|cx| ChatView::new(initial_session.clone(), window, cx));
        let approval_card = cx.new(|cx| ApprovalCardView::new(initial_session.clone(), cx));
        let question_card = cx.new(|cx| QuestionCardView::new(initial_session.clone(), cx));
        let composer = cx
            .new(|cx| ComposerView::new(initial_session.clone(), initial_index_handle.clone(), cx));
        let inspector = cx.new(|cx| {
            let mut view = InspectorView::new(initial_session.clone(), initial_inspector_tab, cx);
            view.set_width(initial_inspector_width, cx);
            view
        });
        let modal_host =
            cx.new(|cx| ModalHostView::new(app_state.clone(), initial_session.clone(), cx));

        let mut subscriptions = Vec::with_capacity(14);

        subscriptions.push(cx.subscribe_in(
            &titlebar,
            window,
            |this, _view, event: &TitlebarEvent, window, cx| {
                this.handle_titlebar_event(*event, window, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &tabbar,
            window,
            |this, _view, event: &TabbarEvent, window, cx| {
                this.handle_tabbar_event(*event, window, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &sidebar,
            window,
            |this, _view, event: &SidebarEvent, window, cx| {
                this.handle_sidebar_event(event.clone(), window, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &chat,
            window,
            |this, _view, event: &ChatViewEvent, _window, cx| {
                this.handle_chat_event(event.clone(), cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &composer,
            window,
            |this, _view, event: &ComposerEvent, window, cx| {
                this.handle_composer_event(event.clone(), window, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &approval_card,
            window,
            |this, _view, event: &ApprovalCardEvent, _window, cx| {
                this.handle_approval_event(event.clone(), cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &question_card,
            window,
            |this, _view, event: &QuestionCardEvent, _window, cx| {
                this.handle_question_event(event.clone(), cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &inspector,
            window,
            |this, _view, event: &InspectorEvent, _window, cx| {
                this.handle_inspector_event(event.clone(), cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &modal_host,
            window,
            |this, _view, event: &ModalEvent, window, cx| {
                this.handle_modal_event(event.clone(), window, cx);
            },
        ));

        subscriptions.push(cx.observe(&app_state, |_this, _state, cx| {
            cx.notify();
        }));

        subscriptions.push(cx.observe_window_appearance(window, |this, window, cx| {
            this.sync_theme_for_window(window, cx);
        }));

        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            let focused = window.is_window_active();
            this.app_state
                .update(cx, |state, cx| state.set_window_focused(focused, cx));
        }));

        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            this.capture_window_geometry(window, cx);
        }));

        let weak_for_should_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak_for_should_close.update(cx, |this, cx| {
                this.capture_window_geometry(window, cx);
                this.persist_preferences_sync(cx);
                this.shutdown_all_tabs();
            });
            true
        });

        let weak_for_closed = cx.entity().downgrade();
        subscriptions.push(cx.on_window_closed(move |cx| {
            let _ = weak_for_closed.update(cx, |this, cx| {
                this.persist_preferences_sync(cx);
                this.shutdown_all_tabs();
            });
        }));

        subscriptions.push(cx.on_app_quit(|this, cx| {
            this.persist_preferences_sync(cx);
            let bridges = this.take_all_bridges_for_shutdown();
            let done_rx = this.tokio_runtime.as_ref().map(|rt| {
                spawn_tokio_oneshot(rt, async move {
                    let mut handles = Vec::with_capacity(bridges.len());
                    for bridge in bridges {
                        handles.push(tokio::spawn(async move {
                            let _ = tokio::time::timeout(
                                QUIT_SHUTDOWN_TIMEOUT,
                                bridge.shutdown_and_wait(),
                            )
                            .await;
                        }));
                    }
                    for handle in handles {
                        let _ = handle.await;
                    }
                })
            });
            async move {
                if let Some(rx) = done_rx {
                    let _ = rx.recv().await;
                }
            }
        }));

        let mut runtimes = HashMap::new();
        if let Some(runtime) = initial_runtime {
            runtimes.insert(initial_tab_id, runtime);
        }

        let mut shell = Self {
            tokio_runtime,
            bridge_factory,
            session_store,
            preferences_path,
            fallback_workspace: canonical_ws,
            app_state,
            runtimes,
            closing_bridges: Vec::new(),
            theme: initial_theme,
            focus_handle: cx.focus_handle(),
            titlebar,
            tabbar,
            sidebar,
            chat,
            approval_card,
            question_card,
            composer,
            inspector,
            modal_host,
            _subscriptions: subscriptions,
            session_refresh_task: None,
        };

        shell
            .composer
            .update(cx, |c, cx| c.focus_editor(window, cx));
        shell.refresh_sidebar_sessions(cx);
        shell
    }

    /// Borrow the root [`AppState`] entity.
    pub const fn app_state(&self) -> &Entity<AppState> {
        &self.app_state
    }

    /// Borrow the [`TitlebarView`] child entity.
    pub const fn titlebar(&self) -> &Entity<TitlebarView> {
        &self.titlebar
    }

    /// Borrow the [`TabbarView`] child entity.
    pub const fn tabbar(&self) -> &Entity<TabbarView> {
        &self.tabbar
    }

    /// Borrow the [`SidebarView`] child entity.
    pub const fn sidebar(&self) -> &Entity<SidebarView> {
        &self.sidebar
    }

    /// Borrow the [`ChatView`] child entity.
    pub const fn chat(&self) -> &Entity<ChatView> {
        &self.chat
    }

    /// Borrow the [`ComposerView`] child entity.
    pub const fn composer(&self) -> &Entity<ComposerView> {
        &self.composer
    }

    /// Borrow the [`ApprovalCardView`] child entity.
    pub const fn approval_card(&self) -> &Entity<ApprovalCardView> {
        &self.approval_card
    }

    /// Borrow the [`QuestionCardView`] child entity.
    pub const fn question_card(&self) -> &Entity<QuestionCardView> {
        &self.question_card
    }

    /// Borrow the [`InspectorView`] child entity.
    pub const fn inspector(&self) -> &Entity<InspectorView> {
        &self.inspector
    }

    /// Borrow the [`ModalHostView`] child entity.
    pub const fn modal_host(&self) -> &Entity<ModalHostView> {
        &self.modal_host
    }

    /// Return the currently active tab's [`SessionViewModel`], if any tab is open.
    pub fn active_session(&self, cx: &App) -> Option<Entity<SessionViewModel>> {
        self.app_state.read(cx).active_session()
    }

    /// Return whether `tab_id`'s bridge is closed, or `None` if `tab_id` has been removed.
    pub fn tab_bridge_is_closed(&self, tab_id: TabId) -> Option<bool> {
        self.runtimes.get(&tab_id).map(|rt| rt.bridge.is_closed())
    }

    /// Open a new workspace tab, spawn its bridge and file index, bind child views to it, and
    /// return its [`TabId`].
    pub fn open_workspace_tab(
        &mut self,
        workspace_root: PathBuf,
        resume: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabId {
        self.prune_closing_bridges();
        let canonical_ws = canonicalize_or_keep(workspace_root);
        self.fallback_workspace.clone_from(&canonical_ws);

        let tab_id = TabId::new();
        let session = cx.new(|_cx| SessionViewModel::new(tab_id, canonical_ws.clone()));
        if let Some(rt) = &self.tokio_runtime {
            let (runtime, _index_handle) = Self::spawn_tab_runtime(
                tab_id,
                &canonical_ws,
                resume,
                rt,
                &self.bridge_factory,
                cx,
            );
            self.runtimes.insert(tab_id, runtime);
        }

        self.app_state.update(cx, |state, cx| {
            state.open_tab_with_id(tab_id, canonical_ws, session, cx);
        });

        self.sync_child_views_to_active_tab(window, cx);
        self.refresh_sidebar_sessions(cx);
        self.persist_preferences(cx);
        cx.notify();
        tab_id
    }

    /// Switch focus to an existing open tab `tab_id`, rebinding all session-scoped child views.
    pub fn select_tab(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let switched = self
            .app_state
            .update(cx, |state, cx| state.switch_tab(tab_id, cx));
        if !switched {
            return false;
        }
        self.sync_child_views_to_active_tab(window, cx);
        self.refresh_sidebar_sessions(cx);
        cx.notify();
        true
    }

    /// Close tab `tab_id`, sending [`UiCommand::Shutdown`] to release its session write lock
    /// immediately, and rebind child views to the fallback active tab if one remains.
    pub fn close_tab(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(runtime) = self.runtimes.remove(&tab_id) {
            runtime.bridge.request_shutdown();
            self.track_closing_bridge(runtime.bridge);
        }
        let removed = self
            .app_state
            .update(cx, |state, cx| state.close_tab(tab_id, cx));
        if removed.is_none() {
            return false;
        }

        if self.app_state.read(cx).active_tab.is_some() {
            self.sync_child_views_to_active_tab(window, cx);
            self.refresh_sidebar_sessions(cx);
        } else {
            self.sidebar
                .update(cx, |sidebar, cx| sidebar.set_session_busy_banner(None, cx));
        }
        cx.notify();
        true
    }

    /// Submit a prompt (or mid-turn steer when busy) to the active tab, optimistically appending
    /// the user message bubble to the transcript before dispatching over the bridge.
    pub fn send_prompt(
        &mut self,
        text: String,
        attachments: Vec<AttachmentDraft>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.active_session(cx) else {
            return;
        };
        let is_busy = session.read(cx).model.is_busy;
        session.update(cx, |vm, cx| {
            let _ = vm.submit_user_prompt(text.clone(), &attachments, cx);
        });
        let cmd = if is_busy {
            UiCommand::Steer { text, attachments }
        } else {
            UiCommand::Prompt { text, attachments }
        };
        self.send_to_active_bridge(cmd, cx);
    }

    /// Request a [`PolicyMode`] transition for the active tab, guarding [`PolicyMode::Yolo`]
    /// behind [`ActiveModal::Confirm`] with [`ConfirmAction::EnableYoloMode`].
    pub fn request_policy_mode(&mut self, mode: PolicyMode, cx: &mut Context<Self>) {
        let Some(session) = self.active_session(cx) else {
            return;
        };
        let current_mode = session.read(cx).model.policy_mode;
        if mode == current_mode {
            return;
        }
        if mode == PolicyMode::Yolo {
            self.app_state.update(cx, |state, cx| {
                state.open_modal(ActiveModal::Confirm(ConfirmAction::EnableYoloMode), cx);
            });
            return;
        }
        self.send_to_active_bridge(UiCommand::SetPolicyMode { mode }, cx);
    }

    /// Request graceful [`UiCommand::Shutdown`] on every currently open tab's bridge actor,
    /// retaining still-closing handles until they terminate so app quit can await them.
    pub fn shutdown_all_tabs(&mut self) {
        self.prune_closing_bridges();
        let closing: Vec<SessionBridgeHandle> = self
            .runtimes
            .drain()
            .map(|(_, runtime)| {
                runtime.bridge.request_shutdown();
                runtime.bridge
            })
            .collect();
        for bridge in closing {
            self.track_closing_bridge(bridge);
        }
    }

    fn prune_closing_bridges(&mut self) {
        self.closing_bridges.retain(|bridge| !bridge.is_closed());
    }

    fn track_closing_bridge(&mut self, bridge: SessionBridgeHandle) {
        self.prune_closing_bridges();
        if bridge.is_closed() {
            return;
        }
        if self.closing_bridges.len() >= MAX_TRACKED_CLOSING_BRIDGES {
            let overflow = self.closing_bridges.len() + 1 - MAX_TRACKED_CLOSING_BRIDGES;
            self.closing_bridges.drain(..overflow);
        }
        self.closing_bridges.push(bridge);
    }

    fn take_all_bridges_for_shutdown(&mut self) -> Vec<SessionBridgeHandle> {
        self.prune_closing_bridges();
        let mut bridges = std::mem::take(&mut self.closing_bridges);
        bridges.extend(self.runtimes.drain().map(|(_, runtime)| {
            runtime.bridge.request_shutdown();
            runtime.bridge
        }));
        bridges
    }

    fn spawn_tab_runtime(
        tab_id: TabId,
        workspace_root: &Path,
        resume: Option<SessionId>,
        tokio_runtime: &TokioRuntime,
        bridge_factory: &BridgeFactoryFn,
        cx: &mut Context<Self>,
    ) -> (TabRuntime, Option<WorkspaceIndexHandle>) {
        let bridge = bridge_factory(tokio_runtime, workspace_root.to_path_buf(), resume);

        let (workspace_index, index_ready_task) = if workspace_root.is_dir() {
            let (handle, ready_rx) =
                WorkspaceIndexHandle::spawn(tokio_runtime, workspace_root.to_path_buf());
            let task = cx.spawn(async move |weak_shell, cx| {
                if ready_rx.recv().await.is_ok() {
                    let _ = weak_shell.update(cx, |_shell, cx| cx.notify());
                }
            });
            (Some(handle), Some(task))
        } else {
            (None, None)
        };

        let event_rx = bridge.clone_events();
        let pump_task = cx.spawn(async move |weak_shell, cx| {
            while let Ok(event) = event_rx.recv().await {
                let keep_running = weak_shell
                    .update(cx, |shell, cx| shell.handle_bridge_event(tab_id, event, cx))
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        });

        let runtime = TabRuntime {
            bridge,
            workspace_index: workspace_index.clone(),
            busy_banner: None,
            _pump_task: pump_task,
            _index_ready_task: index_ready_task,
        };
        (runtime, workspace_index)
    }

    #[allow(clippy::too_many_lines)]
    fn handle_bridge_event(
        &mut self,
        tab_id: TabId,
        event: BridgeEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(session) = self
            .app_state
            .read(cx)
            .tab(tab_id)
            .and_then(|tab| tab.session.clone())
        else {
            return false;
        };

        let is_session_opened = matches!(event, BridgeEvent::SessionOpened { .. });
        let is_auth_saved = matches!(event, BridgeEvent::AuthSaved { .. });
        let is_session_renamed =
            matches!(event, BridgeEvent::Agent(AgentEvent::SessionRenamed { .. }));
        let is_turn_completed =
            matches!(event, BridgeEvent::Agent(AgentEvent::TurnCompleted { .. }));
        let busy_banner = match &event {
            BridgeEvent::SessionBusy {
                session_id,
                message,
            } => Some((*session_id, message.clone())),
            _ => None,
        };

        let effects = session.update(cx, |vm, cx| vm.apply_event(event, cx));

        let is_active_tab = self.app_state.read(cx).active_tab == Some(tab_id);
        let bump_unread = effects.notify_user.is_some();

        if effects.tab_meta_changed || bump_unread || is_session_opened || is_turn_completed {
            let model_snapshot = session.read(cx).model.clone();
            self.app_state.update(cx, |state, cx| {
                state.sync_tab_from_model(tab_id, &model_snapshot, bump_unread, cx);
            });
        }

        if effects.catalog_updated {
            let (models, providers, rules) = {
                let model = &session.read(cx).model;
                (
                    model.catalog_models.clone(),
                    model.configured_providers.clone(),
                    model.permission_rules.clone(),
                )
            };
            self.app_state.update(cx, |state, cx| {
                state.set_catalog(models, providers, rules, cx);
            });
        }

        if effects.refresh_changes {
            let from_turn = session.read(cx).model.changes_from_turn.max(1);
            self.send_to_tab_bridge(tab_id, UiCommand::RefreshChanges { from_turn });
        }
        if effects.refresh_status {
            self.send_to_tab_bridge(tab_id, UiCommand::RefreshStatus);
        }
        if effects.refresh_rewind_points {
            self.send_to_tab_bridge(tab_id, UiCommand::RefreshRewindPoints);
        }

        if effects.open_auth_modal && is_active_tab {
            self.app_state.update(cx, |state, cx| {
                state.open_modal(
                    ActiveModal::Auth {
                        initial_provider: None,
                        required: true,
                    },
                    cx,
                );
            });
        }

        if let Some((busy_sid, busy_msg)) = busy_banner {
            if let Some(runtime) = self.runtimes.get_mut(&tab_id) {
                runtime.busy_banner = Some((busy_sid, busy_msg.clone()));
            }
            if is_active_tab {
                self.sidebar.update(cx, |sidebar, cx| {
                    sidebar.set_session_busy_banner(Some((busy_sid, busy_msg)), cx);
                });
            }
        } else if is_session_opened {
            if let Some(runtime) = self.runtimes.get_mut(&tab_id) {
                runtime.busy_banner = None;
            }
            if is_active_tab {
                self.sidebar
                    .update(cx, |sidebar, cx| sidebar.set_session_busy_banner(None, cx));
            }
        }

        if is_session_opened || is_auth_saved || is_session_renamed || is_turn_completed {
            if is_active_tab {
                self.refresh_sidebar_sessions(cx);
            }
            if is_session_opened {
                self.persist_preferences(cx);
            }
        }

        if let Some(notice) = effects.notify_user
            && self.app_state.read(cx).should_notify_user()
        {
            macos_notify::send_desktop_notification(&notice.title, &notice.body);
        }

        !effects.bridge_closed
    }

    fn sync_child_views_to_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((tab_id, session)) = self
            .app_state
            .read(cx)
            .active_tab_entry()
            .and_then(|tab| tab.session.clone().map(|session| (tab.id, session)))
        else {
            return;
        };

        let (workspace_index, runtime_busy_banner) =
            self.runtimes.get(&tab_id).map_or((None, None), |rt| {
                (rt.workspace_index.clone(), rt.busy_banner.clone())
            });

        self.chat.update(cx, |chat, cx| {
            chat.set_session(session.clone(), cx);
        });
        self.composer.update(cx, |composer, cx| {
            composer.set_session(session.clone(), workspace_index, cx);
        });
        self.approval_card.update(cx, |card, cx| {
            card.set_session(session.clone(), cx);
        });
        self.question_card.update(cx, |card, cx| {
            card.set_session(session.clone(), cx);
        });
        self.inspector.update(cx, |inspector, cx| {
            inspector.set_session(session.clone(), cx);
        });
        self.modal_host.update(cx, |modals, cx| {
            modals.set_session(session.clone(), cx);
        });

        let (catalog_models, configured_providers, permission_rules, busy_banner) = {
            let model = &session.read(cx).model;
            let banner = runtime_busy_banner.or_else(|| {
                model
                    .session_busy_error
                    .as_ref()
                    .zip(model.session_id)
                    .map(|(msg, sid)| (sid, msg.clone()))
            });
            (
                model.catalog_models.clone(),
                model.configured_providers.clone(),
                model.permission_rules.clone(),
                banner,
            )
        };

        if !catalog_models.is_empty() || !configured_providers.is_empty() {
            self.app_state.update(cx, |state, cx| {
                state.set_catalog(catalog_models, configured_providers, permission_rules, cx);
            });
        }

        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_session_busy_banner(busy_banner, cx);
        });

        if self.app_state.read(cx).active_modal.is_none() {
            self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
        }
    }

    fn send_to_tab_bridge(&self, tab_id: TabId, cmd: UiCommand) -> bool {
        let Some(runtime) = self.runtimes.get(&tab_id) else {
            return false;
        };
        if let Err(err) = runtime.bridge.try_send(cmd) {
            tracing::warn!(%tab_id, error = %err, "failed to dispatch UiCommand to tab bridge");
            return false;
        }
        true
    }

    fn send_to_active_bridge(&self, cmd: UiCommand, cx: &mut Context<Self>) {
        let Some(active_tab) = self.app_state.read(cx).active_tab else {
            return;
        };
        if !self.send_to_tab_bridge(active_tab, cmd)
            && let Some(session) = self.active_session(cx)
        {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::Notice {
                        text: "Session runtime is unavailable; try opening a new tab.".to_owned(),
                        is_error: true,
                    },
                    cx,
                );
            });
        }
    }

    fn push_active_notice(&self, text: String, is_error: bool, cx: &mut Context<Self>) {
        if let Some(session) = self.active_session(cx) {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(BridgeEvent::Notice { text, is_error }, cx);
            });
        }
    }

    fn refresh_active_inspector_tab(&self, tab: InspectorTab, cx: &mut Context<Self>) {
        match tab {
            InspectorTab::Changes => {
                let from_turn = self
                    .active_session(cx)
                    .map_or(1, |s| s.read(cx).model.changes_from_turn.max(1));
                self.send_to_active_bridge(UiCommand::RefreshChanges { from_turn }, cx);
            }
            InspectorTab::Git => {
                self.send_to_active_bridge(UiCommand::RefreshGitOverview, cx);
            }
            InspectorTab::Terminal => {
                self.send_to_active_bridge(UiCommand::RefreshBgJobs, cx);
            }
            InspectorTab::Context => {
                self.send_to_active_bridge(UiCommand::RefreshStatus, cx);
            }
            InspectorTab::Timeline => {
                self.send_to_active_bridge(UiCommand::RefreshRewindPoints, cx);
            }
        }
    }

    fn refresh_sidebar_sessions(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(rt)) = (self.session_store.clone(), self.tokio_runtime.as_ref())
        else {
            return;
        };
        let workspace = self
            .app_state
            .read(cx)
            .active_tab_entry()
            .map(|tab| tab.workspace_root.clone())
            .or_else(|| Some(self.fallback_workspace.clone()));

        let rx = spawn_tokio_oneshot(rt, async move {
            store
                .list_recent(workspace.as_deref(), false, SIDEBAR_SESSION_LIMIT)
                .await
        });

        self.session_refresh_task = Some(cx.spawn(async move |weak_shell, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = weak_shell.update(cx, |shell, cx| match result {
                    Ok(items) => {
                        shell
                            .app_state
                            .update(cx, |state, cx| state.set_sessions(items, cx));
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to refresh sidebar sessions");
                    }
                });
            }
        }));
    }

    fn active_workspace_or_fallback(&self, cx: &App) -> PathBuf {
        self.app_state.read(cx).active_tab_entry().map_or_else(
            || self.fallback_workspace.clone(),
            |t| t.workspace_root.clone(),
        )
    }

    fn open_new_tab_in_active_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.active_workspace_or_fallback(cx);
        self.open_workspace_tab(workspace, None, window, cx);
    }

    fn open_workspace_folder_picker(window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open Workspace Folder".into()),
        });

        cx.spawn_in(window, async move |weak_shell, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = weak_shell.update_in(cx, |shell, window, cx| {
                    shell.open_or_focus_workspace(dir, window, cx);
                });
            }
        })
        .detach();
    }

    fn open_or_focus_workspace(
        &mut self,
        workspace: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = canonicalize_or_keep(workspace);
        if let Some(existing_tab) = self.app_state.read(cx).find_tab_by_workspace(&canonical) {
            self.select_tab(existing_tab, window, cx);
            return;
        }
        self.open_workspace_tab(canonical, None, window, cx);
    }

    fn apply_theme_preference(
        &mut self,
        preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.app_state.update(cx, |state, cx| {
            state.set_theme_preference(preference, cx);
        });
        self.sync_theme_for_window(window, cx);
        self.persist_preferences(cx);
    }

    fn sync_theme_for_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pref = self.app_state.read(cx).preferences.theme;
        let next = MedalTheme::resolve(pref, window.appearance());
        if self.theme != next {
            self.theme = next;
            cx.set_global(next);
            cx.notify();
        }
    }

    fn capture_window_geometry(&self, window: &Window, cx: &mut Context<Self>) {
        if let WindowBounds::Windowed(bounds) = window.window_bounds() {
            let geom = WindowGeometry {
                x: f32::from(bounds.origin.x),
                y: f32::from(bounds.origin.y),
                width: f32::from(bounds.size.width),
                height: f32::from(bounds.size.height),
            };
            self.app_state.update(cx, |state, _cx| {
                state.preferences.window_geometry = Some(geom);
            });
        }
    }

    fn persist_preferences(&self, cx: &App) {
        let (Some(path), Some(rt)) = (self.preferences_path.clone(), self.tokio_runtime.as_ref())
        else {
            return;
        };
        let prefs = self.app_state.read(cx).preferences.clone();
        drop(rt.spawn_blocking(move || {
            if let Err(err) = save_preferences(&path, &prefs) {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to persist desktop preferences"
                );
            }
        }));
    }

    fn persist_preferences_sync(&self, cx: &App) {
        let Some(path) = &self.preferences_path else {
            return;
        };
        let prefs = self.app_state.read(cx).preferences.clone();
        if let Err(err) = save_preferences(path, &prefs) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to persist desktop preferences on shutdown"
            );
        }
    }

    fn is_any_editor_composing(&self, cx: &App) -> bool {
        self.composer.read(cx).editor().read(cx).is_composing()
            || self
                .sidebar
                .read(cx)
                .search_editor()
                .read(cx)
                .is_composing()
            || self
                .inspector
                .read(cx)
                .compact_editor()
                .read(cx)
                .is_composing()
    }

    fn can_run_global_shortcut(&self, cx: &App) -> bool {
        !self.is_any_editor_composing(cx) && self.app_state.read(cx).active_modal.is_none()
    }

    fn clear_active_tab_busy_banner(&mut self, cx: &mut Context<Self>) {
        if let Some(active_tab) = self.app_state.read(cx).active_tab
            && let Some(runtime) = self.runtimes.get_mut(&active_tab)
        {
            runtime.busy_banner = None;
        }
        self.sidebar
            .update(cx, |s, cx| s.set_session_busy_banner(None, cx));
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.app_state.update(cx, AppState::toggle_sidebar);
        self.persist_preferences(cx);
    }

    fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        let (now_open, active_tab) = self.app_state.update(cx, |state, cx| {
            state.toggle_inspector(cx);
            (state.inspector_open, state.inspector_tab)
        });
        if now_open {
            self.refresh_active_inspector_tab(active_tab, cx);
        }
        self.persist_preferences(cx);
    }

    fn open_inspector_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        self.app_state.update(cx, |state, cx| {
            state.set_inspector_open(true, cx);
            state.set_inspector_tab(tab, cx);
        });
        self.inspector.update(cx, |insp, cx| insp.set_tab(tab, cx));
        self.refresh_active_inspector_tab(tab, cx);
        self.persist_preferences(cx);
    }

    fn open_model_picker(&mut self, cx: &mut Context<Self>) {
        self.send_to_active_bridge(UiCommand::RefreshCatalog, cx);
        self.app_state.update(cx, |state, cx| {
            state.open_modal(ActiveModal::ModelPicker, cx);
        });
    }

    fn open_settings_modal(&mut self, cx: &mut Context<Self>) {
        self.send_to_active_bridge(UiCommand::RefreshCatalog, cx);
        self.app_state.update(cx, |state, cx| {
            state.open_modal(ActiveModal::Settings, cx);
        });
    }

    fn open_auth_modal(&mut self, cx: &mut Context<Self>) {
        self.app_state.update(cx, |state, cx| {
            state.open_modal(
                ActiveModal::Auth {
                    initial_provider: None,
                    required: false,
                },
                cx,
            );
        });
    }

    fn focus_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let was_closed = !self.app_state.read(cx).sidebar_open;
        if was_closed {
            self.app_state
                .update(cx, |state, cx| state.set_sidebar_open(true, cx));
            self.persist_preferences(cx);
        }
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.focus_search(window, cx));
    }

    fn cycle_policy_mode(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.active_session(cx) else {
            return;
        };
        let current = session.read(cx).model.policy_mode;
        let next = next_policy_mode(current);
        self.request_policy_mode(next, cx);
    }

    // --- Child Event Handlers ---

    fn handle_titlebar_event(
        &mut self,
        event: TitlebarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TitlebarEvent::ToggleSidebar => self.toggle_sidebar(cx),
            TitlebarEvent::ToggleInspector => self.toggle_inspector(cx),
            TitlebarEvent::OpenInspectorTab(tab) => self.open_inspector_tab(tab, cx),
            TitlebarEvent::OpenModelPicker => self.open_model_picker(cx),
            TitlebarEvent::OpenAuthModal => self.open_auth_modal(cx),
            TitlebarEvent::OpenSettings => self.open_settings_modal(cx),
            TitlebarEvent::CyclePolicyMode => self.cycle_policy_mode(cx),
            TitlebarEvent::SelectPolicyMode(mode) => self.request_policy_mode(mode, cx),
            TitlebarEvent::CycleTheme => {
                let current = self.app_state.read(cx).preferences.theme;
                let next = next_theme_preference(current);
                self.apply_theme_preference(next, window, cx);
            }
            TitlebarEvent::OpenWorkspacePicker => Self::open_workspace_folder_picker(window, cx),
        }
    }

    fn handle_tabbar_event(
        &mut self,
        event: TabbarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TabbarEvent::SelectTab(tab_id) => {
                let _ = self.select_tab(tab_id, window, cx);
            }
            TabbarEvent::CloseTab(tab_id) => {
                let _ = self.close_tab(tab_id, window, cx);
            }
            TabbarEvent::NewTab => self.open_new_tab_in_active_workspace(window, cx),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_sidebar_event(
        &mut self,
        event: SidebarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SidebarEvent::NewSession => {
                if self.app_state.read(cx).active_tab.is_some() {
                    self.clear_active_tab_busy_banner(cx);
                    self.send_to_active_bridge(UiCommand::SwitchSession { target: None }, cx);
                } else {
                    self.open_new_tab_in_active_workspace(window, cx);
                }
            }
            SidebarEvent::OpenSession(session_id) => {
                if let Some(existing_tab) = self.app_state.read(cx).find_tab_by_session(session_id)
                {
                    let _ = self.select_tab(existing_tab, window, cx);
                    return;
                }
                if self.app_state.read(cx).active_tab.is_some() {
                    self.clear_active_tab_busy_banner(cx);
                    self.send_to_active_bridge(
                        UiCommand::SwitchSession {
                            target: Some(session_id),
                        },
                        cx,
                    );
                } else {
                    let ws = self.active_workspace_or_fallback(cx);
                    self.open_workspace_tab(ws, Some(session_id), window, cx);
                }
            }
            SidebarEvent::RenameSession { id, title } => {
                if let Some(open_tab) = self.app_state.read(cx).find_tab_by_session(id) {
                    let _ = self.send_to_tab_bridge(open_tab, UiCommand::RenameSession { title });
                    return;
                }
                let (Some(store), Some(rt)) =
                    (self.session_store.clone(), self.tokio_runtime.as_ref())
                else {
                    return;
                };
                let rx =
                    spawn_tokio_oneshot(rt, async move { store.rename_session(id, &title).await });
                cx.spawn(async move |weak_shell, cx| {
                    if let Ok(result) = rx.recv().await {
                        let _ = weak_shell.update(cx, |shell, cx| match result {
                            Ok(_) => {
                                shell
                                    .sidebar
                                    .update(cx, |s, cx| s.set_session_busy_banner(None, cx));
                                shell.refresh_sidebar_sessions(cx);
                            }
                            Err(SessionStoreError::SessionBusy {
                                session_id,
                                message,
                            }) => {
                                shell.sidebar.update(cx, |s, cx| {
                                    s.set_session_busy_banner(Some((session_id, message)), cx);
                                });
                            }
                            Err(err) => {
                                shell.push_active_notice(
                                    format!("Failed to rename session: {err}"),
                                    true,
                                    cx,
                                );
                            }
                        });
                    }
                })
                .detach();
            }
            SidebarEvent::ExportSession { id, json } => {
                let (Some(store), Some(rt)) =
                    (self.session_store.clone(), self.tokio_runtime.clone())
                else {
                    return;
                };
                let workspace = self.active_workspace_or_fallback(cx);
                let id_str = id.to_string();
                let short = &id_str[..id_str.len().min(8)];
                let ext = if json { "json" } else { "md" };
                let suggested = format!("medal-session-{short}.{ext}");
                let format = if json {
                    ExportFormat::Json
                } else {
                    ExportFormat::Markdown
                };

                let prompt_rx = cx.prompt_for_new_path(&workspace, Some(&suggested));
                cx.spawn(async move |weak_shell, cx| {
                    let Ok(Ok(Some(target_path))) = prompt_rx.await else {
                        return;
                    };
                    let export_rx = spawn_tokio_oneshot(&rt, async move {
                        store
                            .export_session_to_file(id, &workspace, Some(&target_path), format)
                            .await
                    });
                    if let Ok(result) = export_rx.recv().await {
                        let _ = weak_shell.update(cx, |shell, cx| match result {
                            Ok(written) => {
                                shell.push_active_notice(
                                    format!("Exported session to {}", written.display()),
                                    false,
                                    cx,
                                );
                            }
                            Err(err) => {
                                shell.push_active_notice(
                                    format!("Failed to export session: {err}"),
                                    true,
                                    cx,
                                );
                            }
                        });
                    }
                })
                .detach();
            }
            SidebarEvent::RequestDeleteSession(session_id) => {
                let title = self
                    .app_state
                    .read(cx)
                    .sessions
                    .iter()
                    .find(|item| item.id == session_id)
                    .map_or_else(
                        || {
                            let s = session_id.to_string();
                            format!("Session {}", &s[..s.len().min(8)])
                        },
                        |item| item.title.clone(),
                    );
                self.app_state.update(cx, |state, cx| {
                    state.open_modal(
                        ActiveModal::Confirm(ConfirmAction::DeleteSession { session_id, title }),
                        cx,
                    );
                });
            }
            SidebarEvent::OpenWorkspaceFolder => Self::open_workspace_folder_picker(window, cx),
            SidebarEvent::SelectRecentWorkspace(path) => {
                self.open_or_focus_workspace(path, window, cx);
            }
            SidebarEvent::RefreshSessions => {
                self.clear_active_tab_busy_banner(cx);
                self.refresh_sidebar_sessions(cx);
            }
            SidebarEvent::OpenSettings => self.open_settings_modal(cx),
            SidebarEvent::OpenAuthModal => self.open_auth_modal(cx),
        }
    }

    fn handle_chat_event(&mut self, event: ChatViewEvent, cx: &mut Context<Self>) {
        match event {
            ChatViewEvent::StarterPrompt(text) => {
                self.send_prompt(text, Vec::new(), cx);
            }
            ChatViewEvent::OpenAuthModal => self.open_auth_modal(cx),
            ChatViewEvent::OpenChangesInspector => {
                self.open_inspector_tab(InspectorTab::Changes, cx);
            }
            ChatViewEvent::RetryTurn => {
                let last_prompt = self.active_session(cx).and_then(|session| {
                    let model = &session.read(cx).model;
                    if model.is_busy {
                        return None;
                    }
                    model.items.iter().rev().find_map(|item| match item {
                        DesktopTranscriptItem::UserMessage { text, .. }
                            if !text.trim().is_empty() =>
                        {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                });
                if let Some(prompt) = last_prompt {
                    self.send_prompt(prompt, Vec::new(), cx);
                }
            }
        }
    }

    fn handle_composer_event(
        &mut self,
        event: ComposerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ComposerEvent::SendCommand(cmd) => {
                if let UiCommand::Prompt { text, attachments }
                | UiCommand::Steer { text, attachments } = &cmd
                    && let Some(session) = self.active_session(cx)
                {
                    session.update(cx, |vm, cx| {
                        let _ = vm.submit_user_prompt(text.clone(), attachments, cx);
                    });
                }
                self.send_to_active_bridge(cmd, cx);
            }
            ComposerEvent::OpenAttachPicker => {
                let receiver = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: true,
                    multiple: true,
                    prompt: Some("Attach Files".into()),
                });
                cx.spawn_in(window, async move |weak_shell, cx| {
                    if let Ok(Ok(Some(paths))) = receiver.await
                        && !paths.is_empty()
                    {
                        let _ = weak_shell.update(cx, |shell, cx| {
                            shell
                                .composer
                                .update(cx, |composer, cx| composer.attach_paths(&paths, cx));
                        });
                    }
                })
                .detach();
            }
            ComposerEvent::Notice { text, is_error } => {
                self.push_active_notice(text, is_error, cx);
            }
        }
    }

    fn handle_approval_event(&mut self, event: ApprovalCardEvent, cx: &mut Context<Self>) {
        match event {
            ApprovalCardEvent::Respond { call_id, decision } => {
                self.clear_active_pending_approval(&call_id, cx);
                self.send_to_active_bridge(UiCommand::ApproveTool { call_id, decision }, cx);
            }
            ApprovalCardEvent::ApproveAndAutoEdit { call_id } => {
                self.clear_active_pending_approval(&call_id, cx);
                self.send_to_active_bridge(
                    UiCommand::SetPolicyMode {
                        mode: PolicyMode::AutoEdit,
                    },
                    cx,
                );
                self.send_to_active_bridge(
                    UiCommand::ApproveTool {
                        call_id,
                        decision: ApprovalDecision::ApproveOnce,
                    },
                    cx,
                );
            }
        }
    }

    fn clear_active_pending_approval(
        &self,
        call_id: &medal_protocol::ToolCallId,
        cx: &mut Context<Self>,
    ) {
        let Some(active_tab) = self.app_state.read(cx).active_tab else {
            return;
        };
        let Some(session) = self.active_session(cx) else {
            return;
        };
        session.update(cx, |vm, cx| {
            let _ = vm.clear_pending_approval(Some(call_id), cx);
        });
        let model_snapshot = session.read(cx).model.clone();
        self.app_state.update(cx, |state, cx| {
            state.sync_tab_from_model(active_tab, &model_snapshot, false, cx);
        });
    }

    fn handle_question_event(&mut self, event: QuestionCardEvent, cx: &mut Context<Self>) {
        match event {
            QuestionCardEvent::Respond { call_id, response } => {
                if let Some(active_tab) = self.app_state.read(cx).active_tab
                    && let Some(session) = self.active_session(cx)
                {
                    session.update(cx, |vm, cx| {
                        let _ = vm.clear_pending_question(Some(&call_id), cx);
                    });
                    let model_snapshot = session.read(cx).model.clone();
                    self.app_state.update(cx, |state, cx| {
                        state.sync_tab_from_model(active_tab, &model_snapshot, false, cx);
                    });
                }
                self.send_to_active_bridge(UiCommand::AnswerQuestion { call_id, response }, cx);
            }
        }
    }

    fn handle_inspector_event(&mut self, event: InspectorEvent, cx: &mut Context<Self>) {
        match event {
            InspectorEvent::SendCommand(cmd) => self.send_to_active_bridge(cmd, cx),
            InspectorEvent::RequestConfirm(action) => {
                self.app_state.update(cx, |state, cx| {
                    state.open_modal(ActiveModal::Confirm(action), cx);
                });
            }
            InspectorEvent::TabChanged(tab) => {
                self.app_state.update(cx, |state, cx| {
                    state.set_inspector_tab(tab, cx);
                });
                self.refresh_active_inspector_tab(tab, cx);
                self.persist_preferences(cx);
            }
            InspectorEvent::Close => {
                self.app_state.update(cx, |state, cx| {
                    state.set_inspector_open(false, cx);
                });
                self.persist_preferences(cx);
            }
        }
    }

    fn handle_modal_event(
        &mut self,
        event: ModalEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ModalEvent::SendCommand(cmd) => self.send_to_active_bridge(cmd, cx),
            ModalEvent::SetThemePreference(pref) => {
                self.apply_theme_preference(pref, window, cx);
            }
            ModalEvent::DeleteSession(session_id) => {
                if self
                    .app_state
                    .read(cx)
                    .find_tab_by_session(session_id)
                    .is_some()
                {
                    let s = session_id.to_string();
                    let short = &s[..s.len().min(8)];
                    self.sidebar.update(cx, |sidebar, cx| {
                        sidebar.set_session_busy_banner(
                            Some((
                                session_id,
                                format!(
                                    "Session {short} is currently open in a tab; switch away or close the tab before deleting."
                                ),
                            )),
                            cx,
                        );
                    });
                    return;
                }
                let (Some(store), Some(rt)) =
                    (self.session_store.clone(), self.tokio_runtime.as_ref())
                else {
                    return;
                };
                let rx =
                    spawn_tokio_oneshot(rt, async move { store.delete_session(session_id).await });
                cx.spawn(async move |weak_shell, cx| {
                    if let Ok(result) = rx.recv().await {
                        let _ = weak_shell.update(cx, |shell, cx| match result {
                            Ok(()) => {
                                shell
                                    .sidebar
                                    .update(cx, |s, cx| s.set_session_busy_banner(None, cx));
                                shell.refresh_sidebar_sessions(cx);
                            }
                            Err(SessionStoreError::SessionBusy {
                                session_id,
                                message,
                            }) => {
                                shell.sidebar.update(cx, |s, cx| {
                                    s.set_session_busy_banner(Some((session_id, message)), cx);
                                });
                            }
                            Err(err) => {
                                shell.push_active_notice(
                                    format!("Failed to delete session: {err}"),
                                    true,
                                    cx,
                                );
                            }
                        });
                    }
                })
                .detach();
            }
            ModalEvent::Close => {
                if self.app_state.read(cx).active_modal.is_none()
                    && self.app_state.read(cx).active_tab.is_some()
                {
                    self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
                }
            }
        }
    }

    // --- Keyboard Shortcut & Action Handlers ---

    fn handle_cmd_shortcut(
        &mut self,
        key: &str,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if shift {
            match key {
                "f" | "F" => {
                    cx.stop_propagation();
                    self.focus_sidebar_search(window, cx);
                }
                "[" | "{" => {
                    if let Some(tab_id) = self.app_state.update(cx, AppState::switch_prev_tab) {
                        cx.stop_propagation();
                        let _ = self.select_tab(tab_id, window, cx);
                    }
                }
                "]" | "}" => {
                    if let Some(tab_id) = self.app_state.update(cx, AppState::switch_next_tab) {
                        cx.stop_propagation();
                        let _ = self.select_tab(tab_id, window, cx);
                    }
                }
                _ => {}
            }
            return;
        }

        match key {
            "n" => {
                cx.stop_propagation();
                self.open_new_tab_in_active_workspace(window, cx);
            }
            "w" => {
                if let Some(active) = self.app_state.read(cx).active_tab {
                    cx.stop_propagation();
                    let _ = self.close_tab(active, window, cx);
                }
            }
            "o" => {
                cx.stop_propagation();
                Self::open_workspace_folder_picker(window, cx);
            }
            "p" => {
                cx.stop_propagation();
                self.open_model_picker(cx);
            }
            "b" => {
                cx.stop_propagation();
                self.toggle_sidebar(cx);
            }
            "i" => {
                cx.stop_propagation();
                self.toggle_inspector(cx);
            }
            "," => {
                cx.stop_propagation();
                self.open_settings_modal(cx);
            }
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => {
                if let Ok(digit) = key.parse::<usize>()
                    && let Some(tab_id) = self
                        .app_state
                        .update(cx, |state, cx| state.switch_tab_by_index(digit - 1, cx))
                {
                    cx.stop_propagation();
                    let _ = self.select_tab(tab_id, window, cx);
                }
            }
            _ => {}
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_any_editor_composing(cx) {
            return;
        }

        let mods = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();

        if mods.platform && !mods.control && !mods.alt {
            if self.app_state.read(cx).active_modal.is_none() {
                self.handle_cmd_shortcut(key, mods.shift, window, cx);
            }
            return;
        }

        if key == "tab" && mods.shift && !mods.platform && !mods.control && !mods.alt {
            if self.app_state.read(cx).active_modal.is_none() {
                cx.stop_propagation();
                self.cycle_policy_mode(cx);
            }
            return;
        }

        if key == "escape" && !mods.platform && !mods.control && !mods.alt && !mods.shift {
            self.handle_escape_key(window, cx);
        }
    }

    fn handle_escape_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.app_state.read(cx).active_modal.is_some() {
            if self.modal_host.read(cx).can_dismiss(cx) {
                cx.stop_propagation();
                self.app_state.update(cx, AppState::close_modal);
                if self.app_state.read(cx).active_tab.is_some() {
                    self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
                }
            }
            return;
        }
        if self.titlebar.read(cx).is_policy_menu_open() {
            cx.stop_propagation();
            self.titlebar.update(cx, TitlebarView::close_policy_menu);
            return;
        }
        if self
            .active_session(cx)
            .is_some_and(|session| session.read(cx).model.is_busy)
        {
            cx.stop_propagation();
            self.send_to_active_bridge(UiCommand::Cancel, cx);
        }
    }

    fn render_no_tabs_placeholder(theme: &MedalTheme, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .p(MedalTheme::space_4())
            .child(
                chrome::card_shell(theme)
                    .p(px(24.0))
                    .gap(MedalTheme::space_3())
                    .items_center()
                    .child(
                        div()
                            .text_size(MedalTheme::text_lg())
                            .text_color(theme.text_primary)
                            .child("No Open Tabs"),
                    )
                    .child(
                        div()
                            .text_size(MedalTheme::text_sm())
                            .text_color(theme.text_secondary)
                            .child("Open a new workspace tab or choose a folder to start."),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .child(
                                chrome::button(
                                    "empty-shell-new-tab",
                                    "New Tab (⌘N)",
                                    ButtonVariant::Primary,
                                    ButtonSize::Md,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _ev, window, cx| {
                                        this.open_new_tab_in_active_workspace(window, cx);
                                    },
                                )),
                            )
                            .child(
                                chrome::button(
                                    "empty-shell-open-folder",
                                    "Open Folder...",
                                    ButtonVariant::Secondary,
                                    ButtonSize::Md,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |_this, _ev, window, cx| {
                                        Self::open_workspace_folder_picker(window, cx);
                                    },
                                )),
                            ),
                    ),
            )
    }
    fn render_center_stage(
        &self,
        has_active_tab: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let has_approval = has_active_tab && self.approval_card.read(cx).has_pending(cx);
        let has_question = has_active_tab && self.question_card.read(cx).has_pending(cx);

        let mut center_stage = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.bg_canvas)
            .overflow_hidden();

        if has_active_tab {
            center_stage = center_stage.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(self.chat.clone()),
            );
            if has_approval {
                center_stage = center_stage.child(self.approval_card.clone());
            }
            if has_question {
                center_stage = center_stage.child(self.question_card.clone());
            }
            center_stage = center_stage.child(self.composer.clone());
        } else {
            center_stage = center_stage.child(Self::render_no_tabs_placeholder(theme, cx));
        }

        center_stage
    }

    fn render_body_row(&self, theme: &MedalTheme, cx: &Context<Self>) -> gpui::Div {
        let (sidebar_open, inspector_open, has_active_tab) = {
            let state = self.app_state.read(cx);
            (
                state.sidebar_open,
                state.inspector_open,
                state.active_tab.is_some(),
            )
        };

        let mut workspace_row = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(self.render_center_stage(has_active_tab, theme, cx));

        if inspector_open && has_active_tab {
            workspace_row = workspace_row.child(self.inspector.clone());
        }

        let main_column = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.tabbar.clone())
            .child(workspace_row);

        let mut body_row = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden();

        if sidebar_open {
            body_row = body_row.child(self.sidebar.clone());
        }
        body_row.child(main_column)
    }
}

impl Render for MainShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let body_row = self.render_body_row(&theme, cx);

        div()
            .id("medal-main-shell")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.bg_canvas)
            .text_color(theme.text_primary)
            .font_family(MedalTheme::ui_font())
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &actions::NewTab, window, cx| {
                if this.can_run_global_shortcut(cx) {
                    this.open_new_tab_in_active_workspace(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &actions::CloseTab, window, cx| {
                if this.can_run_global_shortcut(cx)
                    && let Some(active) = this.app_state.read(cx).active_tab
                {
                    let _ = this.close_tab(active, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &actions::OpenWorkspace, window, cx| {
                if this.can_run_global_shortcut(cx) {
                    Self::open_workspace_folder_picker(window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &actions::OpenModelPicker, _window, cx| {
                    if this.can_run_global_shortcut(cx) {
                        this.open_model_picker(cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::ToggleSidebar, _window, cx| {
                    if this.can_run_global_shortcut(cx) {
                        this.toggle_sidebar(cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::ToggleInspector, _window, cx| {
                    if this.can_run_global_shortcut(cx) {
                        this.toggle_inspector(cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &actions::OpenSettings, _window, cx| {
                if this.can_run_global_shortcut(cx) {
                    this.open_settings_modal(cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &actions::FocusSidebarSearch, window, cx| {
                    if this.can_run_global_shortcut(cx) {
                        this.focus_sidebar_search(window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::CyclePolicyMode, _window, cx| {
                    if this.can_run_global_shortcut(cx) {
                        this.cycle_policy_mode(cx);
                    }
                }),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .child(self.titlebar.clone())
            .child(body_row)
            .child(self.modal_host.clone())
    }
}

fn resolve_tokio_runtime(cx: &mut App) -> Option<TokioRuntime> {
    if let Some(existing) = cx.try_global::<TokioRuntime>() {
        return Some(existing.clone());
    }
    match TokioRuntime::init_global(cx) {
        Ok(rt) => Some(rt),
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize Tokio runtime");
            None
        }
    }
}

fn spawn_tokio_oneshot<F, T>(rt: &TokioRuntime, fut: F) -> async_channel::Receiver<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = async_channel::bounded(1);
    drop(rt.spawn(async move {
        let result = fut.await;
        let _ = tx.send(result).await;
    }));
    rx
}

fn canonicalize_or_keep(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Instant;

    use async_trait::async_trait;
    use futures::stream;
    use gpui::{TestAppContext, VisualTestContext};
    use medal_app::auth::AuthStore;
    use medal_bootstrap::LaunchOptions;
    use medal_bootstrap::client::Launch;
    use medal_bootstrap::config::resolve_config;
    use medal_core::{
        BoxStream, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
        ProviderError,
    };
    use medal_protocol::StopReason;
    use medal_provider::ModelCatalog;
    use tempfile::tempdir;

    use super::*;
    use crate::runtime::bridge::spawn_session_bridge_with_launch;

    const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

    struct StaticReplyProvider;

    #[async_trait]
    impl ModelProvider for StaticReplyProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::claude_5_6()
        }

        async fn stream(
            &self,
            _request: ModelRequest,
        ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
        {
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta("ok".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        }
    }

    fn build_test_launch(ws: &Path, session_dir: &Path) -> Option<Launch> {
        let options = LaunchOptions {
            no_sandbox: true,
            mode: Some(PolicyMode::Standard),
            model: Some("claude-sonnet-5-6".to_owned()),
            session_dir: Some(session_dir.to_path_buf()),
            no_skills: true,
            no_memory: true,
            ..LaunchOptions::new(ws)
        };
        let resolved = resolve_config(
            &options,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .ok()?;
        let mut launch = Launch::new(resolved);
        launch.provider = Some(Arc::new(StaticReplyProvider));
        launch.allow_unconfigured = true;
        launch.options.interactive = true;
        launch.options.auto_title = false;
        launch.options.catalog = Some(ModelCatalog::builtin());
        launch.options.auth_store = Some(AuthStore::default());
        Some(launch)
    }

    fn wait_until<F>(cx: &mut VisualTestContext, label: &str, mut predicate: F)
    where
        F: FnMut(&mut VisualTestContext) -> bool,
    {
        let deadline = Instant::now() + TEST_WAIT_TIMEOUT;
        loop {
            cx.run_until_parked();
            if predicate(cx) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for test condition: {label}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    struct TestShellFixture<'a> {
        ws: tempfile::TempDir,
        _session_dir: tempfile::TempDir,
        rt: TokioRuntime,
        shell: Entity<MainShell>,
        vcx: &'a mut VisualTestContext,
        captured_bridges: Arc<StdMutex<Vec<SessionBridgeHandle>>>,
    }

    fn setup_test_shell(cx: &mut TestAppContext) -> Option<TestShellFixture<'_>> {
        let ws = tempdir();
        assert!(ws.is_ok(), "failed to create workspace tempdir");
        let ws = ws.ok()?;
        let session_dir = tempdir();
        assert!(session_dir.is_ok(), "failed to create session tempdir");
        let session_dir = session_dir.ok()?;
        let session_dir_path = session_dir.path().to_path_buf();

        let captured_bridges: Arc<StdMutex<Vec<SessionBridgeHandle>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let captured_for_factory = Arc::clone(&captured_bridges);

        let rt = cx.update(TokioRuntime::init_global);
        assert!(rt.is_ok(), "failed to init TokioRuntime");
        let rt = rt.ok()?;

        let ws_path = ws.path().to_path_buf();
        let (shell, vcx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            MainShell::new_with_bridge_factory(
                DesktopPreferences::default(),
                ws_path,
                move |rt, ws_root, resume| {
                    let Some(launch) = build_test_launch(&ws_root, &session_dir_path) else {
                        return spawn_session_bridge(rt, ws_root, resume);
                    };
                    let handle = spawn_session_bridge_with_launch(rt, launch, resume);
                    if let Ok(mut list) = captured_for_factory.lock() {
                        list.push(handle.clone());
                    }
                    handle
                },
                window,
                cx,
            )
        });

        Some(TestShellFixture {
            ws,
            _session_dir: session_dir,
            rt,
            shell,
            vcx,
            captured_bridges,
        })
    }

    fn drain_shell_bridges(
        rt: &TokioRuntime,
        shell: &Entity<MainShell>,
        vcx: &mut VisualTestContext,
    ) {
        let bridges = shell.update(vcx, |s, _cx| s.take_all_bridges_for_shutdown());
        rt.handle().block_on(async {
            for bridge in bridges {
                let _ =
                    tokio::time::timeout(QUIT_SHUTDOWN_TIMEOUT, bridge.shutdown_and_wait()).await;
            }
        });
    }

    #[gpui::test]
    fn shutdown_and_close_tab_retain_and_prune_closing_bridges(cx: &mut TestAppContext) {
        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            ws,
            rt,
            shell,
            vcx,
            captured_bridges,
            ..
        } = fixture;

        wait_until(vcx, "tab 1 opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|session| session.read(cx).model.session_id.is_some())
            })
        });

        let tab2_id = shell.update_in(vcx, |s, window, cx| {
            s.open_workspace_tab(ws.path().to_path_buf(), None, window, cx)
        });
        wait_until(vcx, "tab 2 opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.app_state().read(cx).active_tab == Some(tab2_id)
                    && s.active_session(cx)
                        .is_some_and(|session| session.read(cx).model.session_id.is_some())
            })
        });

        // Close tab 2, then simulate window-close -> immediate Cmd+Q (`shutdown_all_tabs` followed
        // by `take_all_bridges_for_shutdown`).
        let (closed_tab2, shutdown_bridges) = shell.update_in(vcx, |s, window, cx| {
            let closed = s.close_tab(tab2_id, window, cx);
            s.shutdown_all_tabs();
            let bridges = s.take_all_bridges_for_shutdown();
            assert!(
                s.closing_bridges.is_empty(),
                "take_all_bridges_for_shutdown must drain retained closing bridges"
            );
            (closed, bridges)
        });
        assert!(closed_tab2);

        rt.handle().block_on(async {
            for bridge in &shutdown_bridges {
                let _ =
                    tokio::time::timeout(QUIT_SHUTDOWN_TIMEOUT, bridge.shutdown_and_wait()).await;
            }
        });

        let all_bridges = captured_bridges
            .lock()
            .map(|list| list.clone())
            .unwrap_or_default();
        assert_eq!(all_bridges.len(), 2);
        for bridge in &all_bridges {
            assert!(
                bridge.is_closed(),
                "all bridges must be fully closed after quit drain"
            );
        }

        // Tracking already-closed bridges immediately prunes them so closing_bridges stays empty.
        shell.update(vcx, |s, _cx| {
            for bridge in &all_bridges {
                s.track_closing_bridge(bridge.clone());
            }
            assert!(s.closing_bridges.is_empty());
        });
    }

    #[gpui::test]
    fn cold_resume_session_busy_banner_survives_tab_switches(cx: &mut TestAppContext) {
        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            ws, rt, shell, vcx, ..
        } = fixture;

        wait_until(vcx, "tab 1 session opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|session| session.read(cx).model.session_id.is_some())
            })
        });

        let (tab1_id, tab1_session, locked_session_id) = shell.read_with(vcx, |s, cx| {
            let tab_id = s.app_state().read(cx).active_tab;
            let session = s.active_session(cx);
            let sid = session.as_ref().and_then(|vm| vm.read(cx).model.session_id);
            (tab_id, session, sid)
        });
        assert!(
            tab1_id.is_some() && tab1_session.is_some() && locked_session_id.is_some(),
            "expected initial tab and session id"
        );
        let (Some(tab1_id), Some(tab1_session), Some(locked_session_id)) =
            (tab1_id, tab1_session, locked_session_id)
        else {
            return;
        };

        // Run a turn on tab 1 so its JSONL file is persisted and its write lock is held on disk.
        shell.update(vcx, |s, cx| {
            s.send_prompt("hold session lock".to_owned(), Vec::new(), cx);
        });
        wait_until(vcx, "tab 1 turn completed", |vcx| {
            tab1_session.read_with(vcx, |vm, _cx| {
                !vm.model.is_busy
                    && vm
                        .model
                        .items
                        .iter()
                        .any(|item| matches!(item, DesktopTranscriptItem::TurnFooter { .. }))
            })
        });

        // Open tab 2 attempting a cold resume of the already-locked session.
        let tab2_id = shell.update_in(vcx, |s, window, cx| {
            s.open_workspace_tab(ws.path().to_path_buf(), Some(locked_session_id), window, cx)
        });

        wait_until(vcx, "tab 2 cold resume SessionBusy", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.session_busy_error.is_some())
            })
        });

        shell.read_with(vcx, |s, cx| {
            assert!(
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.session_id.is_none()),
                "failed cold resume must leave session_id == None"
            );
            assert!(
                s.runtimes
                    .get(&tab2_id)
                    .and_then(|rt| rt.busy_banner.as_ref())
                    .is_some_and(|(sid, _)| *sid == locked_session_id),
                "TabRuntime must preserve the locked SessionId alongside the busy banner"
            );
            assert!(format!("{:?}", s.sidebar().read(cx)).contains("has_busy_banner: true"));
        });

        // Switch away to tab 1 -> sidebar banner clears.
        assert!(shell.update_in(vcx, |s, window, cx| s.select_tab(tab1_id, window, cx)));
        shell.read_with(vcx, |s, cx| {
            assert!(format!("{:?}", s.sidebar().read(cx)).contains("has_busy_banner: false"));
        });

        // Switch back to tab 2 -> sidebar banner must re-display despite session_id == None.
        assert!(shell.update_in(vcx, |s, window, cx| s.select_tab(tab2_id, window, cx)));
        shell.read_with(vcx, |s, cx| {
            assert!(format!("{:?}", s.sidebar().read(cx)).contains("has_busy_banner: true"));
            assert!(
                s.runtimes
                    .get(&tab2_id)
                    .and_then(|rt| rt.busy_banner.as_ref())
                    .is_some_and(|(sid, _)| *sid == locked_session_id)
            );
        });

        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[gpui::test]
    fn open_modal_suppresses_global_shortcuts_and_actions(cx: &mut TestAppContext) {
        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture { rt, shell, vcx, .. } = fixture;

        wait_until(vcx, "configured session opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx).is_some_and(|vm| {
                    let model = &vm.read(cx).model;
                    model.session_id.is_some() && model.provider_ready
                })
            })
        });

        // Open a modal and verify Cmd+N / Cmd+W / Cmd+P / Shift+Tab (both keystrokes and actions)
        // are suppressed while the modal is open.
        shell.update(vcx, |s, cx| {
            s.app_state()
                .update(cx, |state, cx| state.open_modal(ActiveModal::Settings, cx));
        });
        vcx.run_until_parked();

        for keys in ["cmd-n", "cmd-w", "cmd-p", "shift-tab"] {
            vcx.simulate_keystrokes(keys);
            vcx.run_until_parked();
        }
        vcx.dispatch_action(actions::NewTab);
        vcx.dispatch_action(actions::CloseTab);
        vcx.dispatch_action(actions::OpenModelPicker);
        vcx.dispatch_action(actions::CyclePolicyMode);
        vcx.run_until_parked();

        shell.read_with(vcx, |s, cx| {
            let state = s.app_state().read(cx);
            assert_eq!(state.tabs.len(), 1);
            assert_eq!(state.active_modal, Some(ActiveModal::Settings));
            assert!(
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.policy_mode == PolicyMode::Standard)
            );
        });

        // Close modal and verify the same shortcuts work normally again.
        shell.update_in(vcx, |s, window, cx| {
            s.app_state().update(cx, AppState::close_modal);
            s.composer().update(cx, |c, cx| c.focus_editor(window, cx));
        });
        vcx.run_until_parked();

        vcx.simulate_keystrokes("cmd-p");
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert_eq!(
                s.app_state().read(cx).active_modal,
                Some(ActiveModal::ModelPicker)
            );
        });

        shell.update_in(vcx, |s, window, cx| {
            s.app_state().update(cx, AppState::close_modal);
            s.composer().update(cx, |c, cx| c.focus_editor(window, cx));
        });
        vcx.run_until_parked();

        vcx.simulate_keystrokes("cmd-n");
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert_eq!(s.app_state().read(cx).tabs.len(), 2);
        });

        vcx.simulate_keystrokes("cmd-w");
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert_eq!(s.app_state().read(cx).tabs.len(), 1);
        });

        vcx.simulate_keystrokes("shift-tab");
        wait_until(vcx, "Shift+Tab cycles policy mode to AutoEdit", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.policy_mode == PolicyMode::AutoEdit)
            })
        });

        drain_shell_bridges(&rt, &shell, vcx);
    }
}
