//! Root bare-GPUI [`MainShell`] single-session-per-window macOS workbench, multi-window
//! [`WindowRegistry`] coordination, macOS menus/keybindings, drag-resize handles, and
//! [`SessionBridgeHandle`] event pumping.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    App, AppContext as _, BorrowAppContext as _, Bounds, Context, CursorStyle, Entity, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, KeyBinding, KeyDownEvent, Menu, MenuItem,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, OsAction, ParentElement as _,
    PathPromptOptions, Render, StatefulInteractiveElement as _, Styled as _, Subscription,
    SystemMenuType, Task, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowId,
    WindowOptions, div, point, px, size,
};
use medal_protocol::{AgentEvent, ApprovalDecision, PolicyMode, SessionId};

use crate::macos_notify;
use crate::runtime::TokioRuntime;
use crate::runtime::bridge::{BridgeShutdownHandle, SessionBridgeHandle, spawn_session_bridge};
use crate::runtime::file_manager::{delete_entry_blocking, reveal_in_file_manager_blocking};
use crate::runtime::persistence::{
    default_preferences_path, load_desktop_preferences, save_preferences,
};
use crate::runtime::protocol::{AttachmentDraft, BridgeEvent, UiCommand};
use crate::runtime::session_store::{DesktopSessionStore, ExportFormat, SessionStoreError};
use crate::runtime::workspace_index::WorkspaceIndexHandle;
use crate::state::types::{
    ActiveModal, ConfirmAction, DesktopPreferences, DesktopTranscriptItem, InspectorTab,
    SettingsSection, SidebarTab, TabId, ThemePreference, WindowGeometry,
};
use crate::state::{AppState, SessionViewModel, WindowRegistry};
use crate::theme::{MedalTheme, metrics};
use crate::ui::approval_card::{ApprovalCardEvent, ApprovalCardView};
use crate::ui::chat::{ChatView, ChatViewEvent};
use crate::ui::composer::{ComposerEvent, ComposerView};
use crate::ui::inspector::{InspectorEvent, InspectorPaneKind, InspectorView};
use crate::ui::modals::{ModalEvent, ModalHostView};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::question_card::{QuestionCardEvent, QuestionCardView};
use crate::ui::sidebar::{SIDEBAR_RESIZE_MAX_WIDTH, SidebarEvent, SidebarView};
use crate::ui::sidebar_files::is_image_extension;
use crate::ui::titlebar::{TitlebarEvent, TitlebarView, next_policy_mode};

/// Maximum number of persisted sidebar sessions fetched per workspace refresh.
const SIDEBAR_SESSION_LIMIT: usize = 200;
/// Maximum number of ready [`BridgeEvent`]s drained per UI pump turn.
const MAX_BRIDGE_EVENT_BATCH: usize = 128;
/// Width in logical pixels of each vertical panel drag-resize handle.
const RESIZE_HANDLE_WIDTH: f32 = 4.0;
/// Timeout applied when draining active session bridges during application quit.
const QUIT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum number of in-flight closing session bridges retained for graceful app quit.
const MAX_TRACKED_CLOSING_BRIDGES: usize = 64;
/// Cascade step in logical pixels for newly opened Medal windows.
const WINDOW_CASCADE_STEP: f32 = 28.0;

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
        /// Start a fresh chat session in the current window (`Cmd+N`).
        pub struct NewChat,
        "medal::NewChat"
    );
    define_unit_action!(
        /// Open a new Medal Desktop window (`Cmd+Shift+N`).
        pub struct NewWindow,
        "medal::NewWindow"
    );
    define_unit_action!(
        /// Close the active Medal Desktop window (`Cmd+W`).
        pub struct CloseWindow,
        "medal::CloseWindow"
    );
    define_unit_action!(
        /// Open the native folder picker to switch workspace directory (`Cmd+O`).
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
        /// Open the desktop settings sheet (`Cmd+,`).
        pub struct OpenSettings,
        "medal::OpenSettings"
    );
    define_unit_action!(
        /// Reveal and focus the sidebar thread search field (`Cmd+Shift+F`).
        pub struct FocusSidebarSearch,
        "medal::FocusSidebarSearch"
    );
    define_unit_action!(
        /// Open or toggle the sidebar workspace file manager (`Cmd+Shift+E`).
        pub struct ToggleFileManager,
        "medal::ToggleFileManager"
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

#[derive(Default)]
struct ShellKeybindingsBound;

impl gpui::Global for ShellKeybindingsBound {}

fn ensure_shell_keybindings_registered(cx: &mut App) {
    if cx.try_global::<ShellKeybindingsBound>().is_some() {
        return;
    }
    cx.set_global(ShellKeybindingsBound);
    cx.bind_keys([
        KeyBinding::new("cmd-q", actions::Quit, None),
        KeyBinding::new("cmd-n", actions::NewChat, None),
        KeyBinding::new("cmd-shift-n", actions::NewWindow, None),
        KeyBinding::new("cmd-w", actions::CloseWindow, None),
        KeyBinding::new("cmd-o", actions::OpenWorkspace, None),
        KeyBinding::new("cmd-p", actions::OpenModelPicker, None),
        KeyBinding::new("cmd-b", actions::ToggleSidebar, None),
        KeyBinding::new("cmd-i", actions::ToggleInspector, None),
        KeyBinding::new("cmd-,", actions::OpenSettings, None),
        KeyBinding::new("cmd-shift-f", actions::FocusSidebarSearch, None),
        KeyBinding::new("cmd-shift-e", actions::ToggleFileManager, None),
        KeyBinding::new("shift-tab", actions::CyclePolicyMode, None),
        KeyBinding::new("cmd-z", actions::EditUndo, Some("NativeOsPanel")),
        KeyBinding::new("cmd-shift-z", actions::EditRedo, Some("NativeOsPanel")),
        KeyBinding::new("cmd-x", actions::EditCut, Some("NativeOsPanel")),
        KeyBinding::new("cmd-c", actions::EditCopy, Some("NativeOsPanel")),
        KeyBinding::new("cmd-v", actions::EditPaste, Some("NativeOsPanel")),
        KeyBinding::new("cmd-a", actions::EditSelectAll, Some("NativeOsPanel")),
    ]);
}

/// Register the native macOS menu bar (`Medal`, `File`, `Edit`, `View`) and standard shortcuts.
///
/// Native text editing shortcuts (`Cmd+X/C/V/A/Z`) are scoped to `"NativeOsPanel"` so macOS
/// file/save sheets work natively while [`crate::ui::primitives::TextEditor`] handles editing
/// keystrokes directly inside GPUI windows without interference.
pub fn register_app_menus_and_keybindings(cx: &mut App) {
    ensure_shell_keybindings_registered(cx);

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
                MenuItem::action("New Chat", actions::NewChat),
                MenuItem::action("New Window", actions::NewWindow),
                MenuItem::action("Open Workspace...", actions::OpenWorkspace),
                MenuItem::separator(),
                MenuItem::action("Close Window", actions::CloseWindow),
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
                MenuItem::action("Find Threads", actions::FocusSidebarSearch),
            ],
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Toggle Sidebar", actions::ToggleSidebar),
                MenuItem::action("File Explorer", actions::ToggleFileManager),
                MenuItem::action("Toggle Inspector", actions::ToggleInspector),
                MenuItem::separator(),
                MenuItem::action("Switch Model...", actions::OpenModelPicker),
                MenuItem::action("Cycle Policy Mode", actions::CyclePolicyMode),
            ],
        },
    ]);
}

/// Open a new Medal Desktop native macOS window bound to `workspace` and optional `resume` session.
///
/// Applies `cascade_offset` (in logical pixels) to both origin coordinates when opening additional
/// windows, and enforces unified minimum dimensions (`900x600`).
pub fn open_medal_window(
    workspace: impl Into<Option<PathBuf>>,
    resume: Option<SessionId>,
    cascade_offset: f32,
    cx: &mut App,
) -> gpui::Result<WindowHandle<MainShell>> {
    WindowRegistry::init_global(cx);
    let preferences = load_desktop_preferences();
    let bounds = resolve_window_bounds(&preferences, cascade_offset, cx);

    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Medal".into()),
            appears_transparent: true,
            traffic_light_position: Some(MedalTheme::traffic_light_position()),
        }),
        window_min_size: Some(size(
            px(metrics::WINDOW_MIN_WIDTH),
            px(metrics::WINDOW_MIN_HEIGHT),
        )),
        app_id: Some("dev.sunmedalia.medal.desktop".to_owned()),
        ..Default::default()
    };

    cx.open_window(options, |window, cx| {
        cx.new(|cx| MainShell::new_with_resume(preferences, workspace, resume, window, cx))
    })
}

fn resolve_window_bounds(
    preferences: &DesktopPreferences,
    cascade_offset: f32,
    cx: &App,
) -> Bounds<gpui::Pixels> {
    let mut bounds = if let Some(geom) = preferences.window_geometry
        && geom.x.is_finite()
        && geom.y.is_finite()
        && geom.width.is_finite()
        && geom.height.is_finite()
        && geom.width >= metrics::WINDOW_MIN_WIDTH
        && geom.height >= metrics::WINDOW_MIN_HEIGHT
    {
        Bounds::new(
            point(px(geom.x), px(geom.y)),
            size(px(geom.width), px(geom.height)),
        )
    } else {
        Bounds::centered(
            None,
            size(
                px(metrics::WINDOW_DEFAULT_WIDTH),
                px(metrics::WINDOW_DEFAULT_HEIGHT),
            ),
            cx,
        )
    };

    if cascade_offset.is_finite() && cascade_offset.abs() > f32::EPSILON {
        bounds.origin.x += px(cascade_offset);
        bounds.origin.y += px(cascade_offset);
    }
    bounds
}

type BridgeFactoryFn = Rc<dyn Fn(&TokioRuntime, PathBuf, Option<SessionId>) -> SessionBridgeHandle>;

/// Active horizontal panel resize drag state.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ResizeDrag {
    Sidebar { start_x: f32, start_width: f32 },
    Inspector { start_x: f32, start_width: f32 },
}

/// Net sidebar busy-banner state change accumulated across a drained [`BridgeEvent`] batch.
enum BusyBannerUpdate {
    Unchanged,
    Set(SessionId, String),
    Clear,
}

/// Runtime handles bound to the single active workspace session in this window.
struct WindowRuntime {
    session_tab_id: TabId,
    bridge: SessionBridgeHandle,
    workspace_index: Option<WorkspaceIndexHandle>,
    busy_banner: Option<(SessionId, String)>,
    _pump_task: Task<()>,
    index_ready_task: Option<Task<()>>,
}

/// Process-wide preference synchronization state keyed by preferences file path so multiple
/// open Medal windows share one canonical snapshot and write lock without clobbering each other.
struct SharedPathPrefs {
    preferences: DesktopPreferences,
    persist_gen: Arc<AtomicU64>,
    persist_lock: Arc<Mutex<()>>,
}

#[derive(Default)]
struct SharedPreferencesRegistry {
    by_path: HashMap<PathBuf, SharedPathPrefs>,
}

impl gpui::Global for SharedPreferencesRegistry {}

impl SharedPreferencesRegistry {
    fn init_global(cx: &mut App) {
        if cx.try_global::<Self>().is_none() {
            cx.set_global(Self::default());
        }
    }
}

/// Root GPUI entity assembling the single-session-per-window Medal Desktop macOS workbench.
pub struct MainShell {
    window_id: WindowId,
    tokio_runtime: Option<TokioRuntime>,
    bridge_factory: BridgeFactoryFn,
    session_store: Option<DesktopSessionStore>,
    preferences_path: Option<PathBuf>,
    last_persisted_preferences: DesktopPreferences,
    last_persisted_prefs_rev: u64,
    preferences_persist_gen: Arc<AtomicU64>,
    preferences_persist_lock: Arc<Mutex<()>>,
    workspace_root: PathBuf,
    app_state: Entity<AppState>,
    runtime: Option<WindowRuntime>,
    closing_bridges: Vec<BridgeShutdownHandle>,
    active_resize: Option<ResizeDrag>,
    theme: MedalTheme,
    focus_handle: FocusHandle,

    titlebar: Entity<TitlebarView>,
    sidebar: Entity<SidebarView>,
    chat: Entity<ChatView>,
    approval_card: Entity<ApprovalCardView>,
    question_card: Entity<QuestionCardView>,
    composer: Entity<ComposerView>,
    inspector: Entity<InspectorView>,
    inspector_expanded: bool,
    modal_host: Entity<ModalHostView>,

    _subscriptions: Vec<Subscription>,
    session_refresh_task: Option<Task<()>>,
}

impl fmt::Debug for MainShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MainShell")
            .field("window_id", &self.window_id)
            .field("has_runtime", &self.runtime.is_some())
            .field("closing_bridges", &self.closing_bridges.len())
            .field("workspace_root", &self.workspace_root)
            .field("has_session_store", &self.session_store.is_some())
            .field("has_preferences_path", &self.preferences_path.is_some())
            .field("refreshing_sessions", &self.session_refresh_task.is_some())
            .field("theme_is_dark", &self.theme.is_dark)
            .finish_non_exhaustive()
    }
}

impl Drop for MainShell {
    fn drop(&mut self) {
        self.shutdown_session();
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
        Self::new_with_resume(preferences, initial_workspace, None, window, cx)
    }

    /// Construct the production [`MainShell`] optionally resuming a specific [`SessionId`].
    pub fn new_with_resume(
        preferences: DesktopPreferences,
        initial_workspace: impl Into<Option<PathBuf>>,
        resume: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pref_path = default_preferences_path();
        let preferences_path = pref_path.is_absolute().then_some(pref_path);
        Self::new_internal(
            preferences,
            initial_workspace.into(),
            resume,
            Rc::new(spawn_session_bridge),
            Some(DesktopSessionStore::default_store()),
            preferences_path,
            window,
            cx,
        )
    }

    /// Construct an offline-testable [`MainShell`] using an injected session bridge factory.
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
        Self::new_with_bridge_factory_and_resume(
            preferences,
            initial_workspace,
            None,
            bridge_factory,
            window,
            cx,
        )
    }

    /// Construct an offline-testable [`MainShell`] with an injected bridge factory and optional
    /// initial [`SessionId`] to resume.
    pub fn new_with_bridge_factory_and_resume<F>(
        preferences: DesktopPreferences,
        initial_workspace: PathBuf,
        resume: Option<SessionId>,
        bridge_factory: F,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self
    where
        F: Fn(&TokioRuntime, PathBuf, Option<SessionId>) -> SessionBridgeHandle + 'static,
    {
        Self::new_internal(
            preferences,
            Some(initial_workspace),
            resume,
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

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn new_internal(
        preferences: DesktopPreferences,
        initial_workspace: Option<PathBuf>,
        resume: Option<SessionId>,
        bridge_factory: BridgeFactoryFn,
        session_store: Option<DesktopSessionStore>,
        preferences_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tokio_runtime = resolve_tokio_runtime(cx);
        ensure_shell_keybindings_registered(cx);
        WindowRegistry::init_global(cx);
        SharedPreferencesRegistry::init_global(cx);
        let window_id = window.window_handle().window_id();

        let (preferences, preferences_persist_gen, preferences_persist_lock) =
            if let Some(path) = preferences_path.clone() {
                cx.update_global::<SharedPreferencesRegistry, _>(|reg, _cx| {
                    let entry = reg.by_path.entry(path).or_insert_with(|| SharedPathPrefs {
                        preferences: preferences.clone(),
                        persist_gen: Arc::new(AtomicU64::new(0)),
                        persist_lock: Arc::new(Mutex::new(())),
                    });
                    (
                        entry.preferences.clone(),
                        Arc::clone(&entry.persist_gen),
                        Arc::clone(&entry.persist_lock),
                    )
                })
            } else {
                (
                    preferences,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(Mutex::new(())),
                )
            };

        let initial_theme = MedalTheme::resolve(preferences.theme, window.appearance());
        cx.set_global(initial_theme);

        // Unbound child views need a model, but the landing page must never
        // register a workspace, start a bridge, or index the process directory.
        let bound = initial_workspace.is_some();
        let canonical_ws = initial_workspace.map_or_else(PathBuf::new, canonicalize_or_keep);
        let initial_inspector_width = preferences.inspector_width;

        let app_state = cx.new(|_cx| {
            let mut state = AppState::new(preferences);
            state.window_focused = window.is_window_active();
            state
        });

        let session_tab_id = TabId::new();
        let initial_session =
            cx.new(|_cx| SessionViewModel::new(session_tab_id, canonical_ws.clone()));
        let bound_tab_id = if bound {
            app_state.update(cx, |state, cx| {
                state.set_active_session(canonical_ws.clone(), initial_session.clone(), cx)
            })
        } else {
            session_tab_id
        };
        initial_session.update(cx, |vm, _cx| {
            vm.tab_id = bound_tab_id;
        });

        if bound {
            cx.update_global::<WindowRegistry, _>(|reg, _| {
                reg.register(window_id, resume, canonical_ws.clone());
            });
        }

        let (initial_runtime, initial_index_handle) = match tokio_runtime.as_ref().filter(|_| bound)
        {
            Some(rt) => {
                let (runtime, index) = Self::spawn_window_runtime(
                    bound_tab_id,
                    &canonical_ws,
                    resume,
                    rt,
                    &bridge_factory,
                    cx,
                );
                (Some(runtime), index)
            }
            None => (None, None),
        };

        let titlebar = cx.new(|cx| TitlebarView::new(app_state.clone(), cx));
        let sidebar = cx.new(|cx| {
            let mut view = SidebarView::new(app_state.clone(), cx);
            view.set_workspace_index(initial_index_handle.clone(), cx);
            view
        });
        let chat = cx.new(|cx| ChatView::new(initial_session.clone(), window, cx));
        let approval_card = cx.new(|cx| ApprovalCardView::new(initial_session.clone(), cx));
        let question_card = cx.new(|cx| QuestionCardView::new(initial_session.clone(), cx));
        let composer = cx.new(|cx| {
            ComposerView::new(
                app_state.clone(),
                initial_session.clone(),
                initial_index_handle.clone(),
                cx,
            )
        });
        let initial_inspector_visible = {
            let state = app_state.read(cx);
            state.inspector_open && state.active_tab.is_some()
        };
        let inspector = cx.new(|cx| {
            let mut view = InspectorView::new_launcher(initial_session.clone(), cx);
            view.set_width(initial_inspector_width, cx);
            view.set_drawer_visible(initial_inspector_visible, cx);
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
            &sidebar,
            window,
            |this, _view, event: &SidebarEvent, window, cx| {
                this.handle_sidebar_event(event.clone(), window, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &chat,
            window,
            |this, _view, event: &ChatViewEvent, window, cx| {
                this.handle_chat_event(event.clone(), window, cx);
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
            |this, _view, event: &InspectorEvent, window, cx| {
                this.handle_inspector_event(event.clone(), window, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &modal_host,
            window,
            |this, _view, event: &ModalEvent, window, cx| {
                this.handle_modal_event(event.clone(), window, cx);
            },
        ));

        subscriptions.push(cx.observe(&app_state, |this, state, cx| {
            let (prefs_changed, inspector_visible) = {
                let s = state.read(cx);
                (
                    s.prefs_rev != this.last_persisted_prefs_rev,
                    s.inspector_open && s.active_tab.is_some(),
                )
            };
            this.inspector
                .update(cx, |v, cx| v.set_drawer_visible(inspector_visible, cx));
            if this.active_resize.is_none() && prefs_changed {
                this.persist_preferences(cx);
            }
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
            this.sync_inspector_live_width(window, cx);
        }));

        if !cfg!(test) && !crate::ui::primitives::syntax::is_syntax_engine_ready() {
            crate::ui::primitives::syntax::prewarm_syntax_highlighter();
            let mut syntax_rx = crate::ui::primitives::syntax::subscribe_syntax_ready();
            cx.spawn(async move |_weak, cx| {
                while !*syntax_rx.borrow() {
                    if syntax_rx.changed().await.is_err() {
                        return;
                    }
                }
                let _ = cx.update(App::refresh_windows);
            })
            .detach();
        }

        let weak_for_should_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak_for_should_close.update(cx, |this, cx| {
                this.capture_window_geometry(window, cx);
                this.persist_preferences_sync(cx);
                this.unregister_window(cx);
                this.inspector.update(cx, InspectorView::close_terminal);
                this.shutdown_session();
            });
            true
        });

        let weak_for_closed = cx.entity().downgrade();
        subscriptions.push(cx.on_window_closed(move |cx| {
            // `App::on_window_closed` is application-wide in GPUI 0.2.2: only tear down this
            // `MainShell` when its own `window_id` is no longer open, never when another window closes.
            let _ = weak_for_closed.update(cx, |this, cx| {
                if cx.windows().iter().any(|w| w.window_id() == this.window_id) {
                    return;
                }
                this.persist_preferences_sync(cx);
                this.unregister_window(cx);
                this.inspector.update(cx, InspectorView::close_terminal);
                this.shutdown_session();
            });
        }));

        subscriptions.push(cx.on_app_quit(|this, cx| {
            this.persist_preferences_sync(cx);
            this.unregister_window(cx);
            this.inspector.update(cx, InspectorView::close_terminal);
            let bridges = this.take_all_bridges_for_shutdown();
            // Empty windows and already drained sessions need no cross-runtime wait.
            let done_rx = this
                .tokio_runtime
                .as_ref()
                .filter(|_| !bridges.is_empty())
                .map(|rt| {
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

        let (last_persisted_preferences, last_persisted_prefs_rev) = {
            let state = app_state.read(cx);
            (state.preferences.clone(), state.prefs_rev)
        };
        let mut shell = Self {
            window_id,
            tokio_runtime,
            bridge_factory,
            session_store,
            preferences_path,
            last_persisted_preferences,
            last_persisted_prefs_rev,
            preferences_persist_gen,
            preferences_persist_lock,
            workspace_root: canonical_ws,
            app_state,
            runtime: initial_runtime,
            closing_bridges: Vec::new(),
            active_resize: None,
            theme: initial_theme,
            focus_handle: cx.focus_handle(),
            titlebar,
            sidebar,
            chat,
            approval_card,
            question_card,
            composer,
            inspector,
            inspector_expanded: false,
            modal_host,
            _subscriptions: subscriptions,
            session_refresh_task: None,
        };

        if bound {
            shell
                .composer
                .update(cx, |c, cx| c.focus_editor(window, cx));
        } else {
            window.focus(&shell.focus_handle);
        }
        shell.refresh_sidebar_sessions(cx);
        shell
    }

    /// Return this window's GPUI [`WindowId`].
    pub const fn window_id(&self) -> WindowId {
        self.window_id
    }

    /// Borrow the root [`AppState`] entity.
    pub const fn app_state(&self) -> &Entity<AppState> {
        &self.app_state
    }

    /// Borrow the [`TitlebarView`] child entity.
    pub const fn titlebar(&self) -> &Entity<TitlebarView> {
        &self.titlebar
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

    /// Return whether the right inspector drawer is currently expanded to full width.
    pub const fn is_inspector_expanded(&self) -> bool {
        self.inspector_expanded
    }

    /// Borrow the [`ModalHostView`] child entity.
    pub const fn modal_host(&self) -> &Entity<ModalHostView> {
        &self.modal_host
    }

    /// Return this window's active [`SessionViewModel`].
    pub fn active_session(&self, cx: &App) -> Option<Entity<SessionViewModel>> {
        self.app_state.read(cx).active_session()
    }

    /// Return whether this window's active session bridge has closed, or `None` if shut down.
    pub fn bridge_is_closed(&self) -> Option<bool> {
        self.runtime.as_ref().map(|rt| rt.bridge.is_closed())
    }

    /// Switch this window to a different workspace directory (gracefully shutting down the prior
    /// session bridge and rebinding all child views to a fresh session).
    pub fn switch_workspace(
        &mut self,
        workspace_root: PathBuf,
        resume: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prune_closing_bridges();
        self.clear_busy_banner(cx);
        let canonical_ws = canonicalize_or_keep(workspace_root);
        self.workspace_root.clone_from(&canonical_ws);

        if let Some(old_runtime) = self.runtime.take() {
            self.track_closing_bridge(old_runtime.bridge.into_shutdown_handle());
        }

        let next_tab_id = TabId::new();
        let next_session = cx.new(|_cx| SessionViewModel::new(next_tab_id, canonical_ws.clone()));
        let bound_tab_id = self.app_state.update(cx, |state, cx| {
            state.set_active_session(canonical_ws.clone(), next_session.clone(), cx)
        });
        next_session.update(cx, |vm, _cx| {
            vm.tab_id = bound_tab_id;
        });

        if cx.try_global::<WindowRegistry>().is_some() {
            let wid = self.window_id;
            cx.update_global::<WindowRegistry, _>(|reg, _cx| {
                reg.register(wid, resume, canonical_ws.clone());
            });
        }

        if let Some(rt) = &self.tokio_runtime {
            let (runtime, _index_handle) = Self::spawn_window_runtime(
                bound_tab_id,
                &canonical_ws,
                resume,
                rt,
                &self.bridge_factory,
                cx,
            );
            self.runtime = Some(runtime);
        }

        self.sync_child_views_to_active_session(window, cx);
        self.refresh_sidebar_sessions(cx);
        self.persist_preferences(cx);
        cx.notify();
    }

    /// Start a fresh chat session in the current window (`Cmd+N`).
    pub fn start_new_chat(&mut self, cx: &mut Context<Self>) {
        self.clear_busy_banner(cx);
        self.send_to_active_bridge(UiCommand::SwitchSession { target: None }, cx);
    }

    fn start_new_chat_in_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.runtime.as_ref().is_none_or(|rt| rt.bridge.is_closed())
            && self.workspace_root.is_dir()
        {
            let ws = self.workspace_root.clone();
            self.switch_workspace(ws, None, window, cx);
            return;
        }
        self.start_new_chat(cx);
    }

    /// Open a new Medal Desktop window for the active workspace (`Cmd+Shift+N`).
    pub fn open_new_window(&self, cx: &mut Context<Self>) {
        let workspace = self.active_session(cx).map(|_| self.workspace_root.clone());
        let step_count = u16::try_from(cx.windows().len().min(8)).unwrap_or(1);
        let cascade = f32::from(step_count) * WINDOW_CASCADE_STEP;
        if let Err(err) = open_medal_window(workspace, None, cascade, cx) {
            tracing::error!(error = %err, "failed to open new Medal Desktop window");
        }
    }

    /// Close this window gracefully, releasing its active session write lock immediately (`Cmd+W`).
    pub fn close_current_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_window_geometry(window, cx);
        self.persist_preferences_sync(cx);
        self.unregister_window(cx);
        self.inspector.update(cx, InspectorView::close_terminal);
        self.shutdown_session();
        window.remove_window();
    }

    /// Open Settings directly on `section`, refreshing catalog and live config snapshots.
    pub fn open_settings_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        let section = if self.active_session(cx).is_some() {
            section
        } else {
            SettingsSection::Appearance
        };
        self.composer.update(cx, |composer, cx| {
            composer.close_context(cx);
            composer.close_branch(cx);
            composer.close_policy_menu(cx);
            let _ = composer.close_model_menu(cx);
            let _ = composer.close_effort_menu(cx);
        });
        self.send_to_active_bridge(UiCommand::RefreshCatalog, cx);
        self.send_to_active_bridge(UiCommand::RefreshConfig, cx);
        self.app_state.update(cx, |state, cx| {
            state.open_settings(section, cx);
        });
    }

    /// Submit a prompt (or mid-turn steer when busy) to the active session, optimistically
    /// appending the user message bubble before dispatching over the bridge.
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
        let snapshot = session.update(cx, |vm, cx| {
            let _ = vm.submit_user_prompt(text.clone(), &attachments, cx);
            if !is_busy {
                vm.model.is_busy = true;
                vm.model.recompute_tab_status();
            }
            vm.model.tab_meta_snapshot()
        });
        if let Some(active_tab) = self.app_state.read(cx).active_tab {
            self.app_state.update(cx, |state, cx| {
                state.sync_tab_from_snapshot(active_tab, &snapshot, false, cx);
            });
        }
        let cmd = if is_busy {
            UiCommand::Steer { text, attachments }
        } else {
            UiCommand::Prompt { text, attachments }
        };
        self.send_to_active_bridge(cmd, cx);
    }

    /// Request a [`PolicyMode`] transition for the active session, guarding [`PolicyMode::Yolo`]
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

    /// Request graceful [`UiCommand::Shutdown`] on this window's active bridge actor, dropping
    /// `event_rx` immediately and retaining lightweight shutdown handles for clean app quit.
    pub fn shutdown_session(&mut self) {
        self.prune_closing_bridges();
        if let Some(runtime) = self.runtime.take() {
            self.track_closing_bridge(runtime.bridge.into_shutdown_handle());
        }
    }

    /// Return whether this window still owns a live or still-draining session bridge, pruning
    /// bridges that have already finished shutting down.
    pub fn has_live_bridges(&mut self) -> bool {
        self.prune_closing_bridges();
        self.runtime.is_some() || !self.closing_bridges.is_empty()
    }

    fn unregister_window(&self, cx: &mut Context<Self>) {
        if cx.try_global::<WindowRegistry>().is_some() {
            let wid = self.window_id;
            cx.update_global::<WindowRegistry, _>(|reg, _cx| {
                let _ = reg.unregister(wid);
            });
        }
    }

    fn prune_closing_bridges(&mut self) {
        self.closing_bridges.retain(|bridge| !bridge.is_closed());
    }

    fn track_closing_bridge(&mut self, bridge: BridgeShutdownHandle) {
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

    fn take_all_bridges_for_shutdown(&mut self) -> Vec<BridgeShutdownHandle> {
        self.prune_closing_bridges();
        let mut bridges = std::mem::take(&mut self.closing_bridges);
        if let Some(runtime) = self.runtime.take() {
            bridges.push(runtime.bridge.into_shutdown_handle());
        }
        bridges
    }

    fn spawn_window_runtime(
        session_tab_id: TabId,
        workspace_root: &Path,
        resume: Option<SessionId>,
        tokio_runtime: &TokioRuntime,
        bridge_factory: &BridgeFactoryFn,
        cx: &mut Context<Self>,
    ) -> (WindowRuntime, Option<WorkspaceIndexHandle>) {
        let bridge = bridge_factory(tokio_runtime, workspace_root.to_path_buf(), resume);

        let (workspace_index, index_ready_task) = if workspace_root.is_dir() {
            let (handle, ready_rx) =
                WorkspaceIndexHandle::spawn(tokio_runtime, workspace_root.to_path_buf());
            let task = cx.spawn(async move |weak_shell, cx| {
                if ready_rx.recv().await.is_ok() {
                    let _ = weak_shell.update(cx, |shell, cx| {
                        shell.composer.update(cx, ComposerView::refresh_at_popup);
                        shell.sidebar.update(cx, |sidebar, cx| {
                            let idx = shell
                                .runtime
                                .as_ref()
                                .and_then(|rt| rt.workspace_index.clone());
                            sidebar.set_workspace_index(idx, cx);
                        });
                        cx.notify();
                    });
                }
            });
            (Some(handle), Some(task))
        } else {
            (None, None)
        };

        let event_rx = bridge.clone_events();
        let pump_task = cx.spawn(async move |weak_shell, cx| {
            let mut batch = Vec::with_capacity(16);
            while let Ok(first) = event_rx.recv().await {
                batch.clear();
                batch.push(first);
                while batch.len() < MAX_BRIDGE_EVENT_BATCH {
                    match event_rx.try_recv() {
                        Ok(next) => batch.push(next),
                        Err(_) => break,
                    }
                }
                let keep_running = weak_shell
                    .update(cx, |shell, cx| {
                        shell.handle_bridge_events_batch(session_tab_id, &mut batch, cx)
                    })
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        });

        let runtime = WindowRuntime {
            session_tab_id,
            bridge,
            workspace_index: workspace_index.clone(),
            busy_banner: None,
            _pump_task: pump_task,
            index_ready_task,
        };
        (runtime, workspace_index)
    }

    #[allow(clippy::too_many_lines)]
    fn handle_bridge_events_batch(
        &mut self,
        session_tab_id: TabId,
        events: &mut Vec<BridgeEvent>,
        cx: &mut Context<Self>,
    ) -> bool {
        if events.is_empty() {
            return true;
        }
        if self
            .runtime
            .as_ref()
            .is_none_or(|rt| rt.session_tab_id != session_tab_id)
        {
            events.clear();
            return false;
        }
        let Some(session) = self.active_session(cx) else {
            events.clear();
            return false;
        };

        let mut is_session_opened = false;
        let mut is_auth_saved = false;
        let mut is_session_renamed = false;
        let mut is_turn_completed = false;
        let mut is_git_branch_switched = false;
        let mut busy_banner_update = BusyBannerUpdate::Unchanged;

        for event in events.iter() {
            match event {
                BridgeEvent::SessionOpened { .. } => {
                    is_session_opened = true;
                    busy_banner_update = BusyBannerUpdate::Clear;
                }
                BridgeEvent::AuthSaved { .. } => {
                    is_auth_saved = true;
                }
                BridgeEvent::Agent(AgentEvent::SessionRenamed { .. }) => {
                    is_session_renamed = true;
                }
                BridgeEvent::Agent(AgentEvent::TurnCompleted { .. }) => {
                    is_turn_completed = true;
                }
                BridgeEvent::GitBranchFinished(Ok(_)) => {
                    is_git_branch_switched = true;
                }
                BridgeEvent::SessionBusy {
                    session_id,
                    message,
                } => {
                    busy_banner_update = BusyBannerUpdate::Set(*session_id, message.clone());
                }
                _ => {}
            }
        }

        let effects = session.update(cx, |vm, cx| vm.apply_events_batch(events.drain(..), cx));
        let bump_unread = effects.notify_user.is_some();

        if effects.tab_meta_changed || bump_unread || is_session_opened || is_turn_completed {
            let snapshot = session.read(cx).tab_meta_snapshot();
            let active_sid = snapshot.session_id;
            let active_ws = snapshot.workspace_root.clone();
            self.app_state.update(cx, |state, cx| {
                state.sync_tab_from_snapshot(session_tab_id, &snapshot, bump_unread, cx);
            });
            if cx.try_global::<WindowRegistry>().is_some() {
                let wid = self.window_id;
                cx.update_global::<WindowRegistry, _>(|reg, _cx| {
                    reg.update_session(wid, active_sid, Some(active_ws));
                });
            }
        }

        if effects.catalog_updated {
            let (models, providers, rules) = {
                let model = &session.read(cx).model;
                (
                    Arc::clone(&model.catalog_models),
                    model.configured_providers.clone(),
                    model.permission_rules.clone(),
                )
            };
            self.app_state.update(cx, |state, cx| {
                state.set_catalog(models, providers, rules, cx);
            });
        }

        if effects.config_updated
            && let Some(snapshot) = session.read(cx).model.config_snapshot.clone()
        {
            self.app_state.update(cx, |state, cx| {
                state.set_config_snapshot(snapshot, cx);
            });
        }

        if effects.refresh_changes {
            let from_turn = session.read(cx).model.changes_from_turn.max(1);
            self.send_to_active_bridge(UiCommand::RefreshChanges { from_turn }, cx);
        }
        if effects.refresh_status {
            self.send_to_active_bridge(UiCommand::RefreshStatus, cx);
        }
        if effects.refresh_rewind_points {
            self.send_to_active_bridge(UiCommand::RefreshRewindPoints, cx);
        }

        if is_session_opened && self.app_state.read(cx).inspector_open {
            match self.inspector.read(cx).active_pane_kind() {
                InspectorPaneKind::Launcher => {
                    self.send_to_active_bridge(UiCommand::RefreshGitOverview, cx);
                }
                InspectorPaneKind::Git => {
                    self.refresh_active_inspector_tab(InspectorTab::Git, cx);
                }
                InspectorPaneKind::Terminal => {
                    self.refresh_active_inspector_tab(InspectorTab::Terminal, cx);
                }
                InspectorPaneKind::Changes | InspectorPaneKind::FilePreview => {}
            }
        }
        if is_turn_completed && self.app_state.read(cx).inspector_open {
            match self.inspector.read(cx).active_pane_kind() {
                InspectorPaneKind::Launcher | InspectorPaneKind::Git => {
                    self.send_to_active_bridge(UiCommand::RefreshGitOverview, cx);
                }
                InspectorPaneKind::Terminal => {
                    self.send_to_active_bridge(UiCommand::RefreshBgJobs, cx);
                }
                InspectorPaneKind::Changes | InspectorPaneKind::FilePreview => {}
            }
        }
        if effects.refresh_changes || effects.refresh_workspace_index || is_git_branch_switched {
            self.sidebar
                .update(cx, SidebarView::mark_file_tree_stale_or_refresh);
            self.inspector
                .update(cx, InspectorView::reload_open_file_previews);
        }
        if effects.refresh_workspace_index || is_git_branch_switched {
            self.trigger_workspace_index_refresh(cx);
        }

        // Note: When `!provider_ready` (`effects.open_auth_modal`), intentionally DO NOT pop up a
        // blocking modal on cold start. The minimal welcome canvas, sidebar, and
        // composer surface non-intrusive setup links directly to Settings -> Models.

        match busy_banner_update {
            BusyBannerUpdate::Set(busy_sid, busy_msg) => {
                if let Some(runtime) = &mut self.runtime {
                    runtime.busy_banner = Some((busy_sid, busy_msg.clone()));
                }
                self.sidebar.update(cx, |sidebar, cx| {
                    sidebar.set_session_busy_banner(Some((busy_sid, busy_msg)), cx);
                });
            }
            BusyBannerUpdate::Clear => {
                if let Some(runtime) = &mut self.runtime {
                    runtime.busy_banner = None;
                }
                self.sidebar
                    .update(cx, |sidebar, cx| sidebar.set_session_busy_banner(None, cx));
            }
            BusyBannerUpdate::Unchanged => {}
        }

        if is_session_opened || is_auth_saved || is_session_renamed || is_turn_completed {
            self.refresh_sidebar_sessions(cx);
            if is_session_opened {
                self.persist_preferences(cx);
            }
        }

        if let Some(notice) = effects.notify_user {
            self.sync_shared_preferences_into_window(cx);
            if self.app_state.read(cx).should_notify_user() {
                macos_notify::send_desktop_notification(&notice.title, &notice.body);
            }
        }

        !effects.bridge_closed
    }

    fn sync_child_views_to_active_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.active_session(cx) else {
            return;
        };

        let (workspace_index, runtime_busy_banner) =
            self.runtime.as_ref().map_or((None, None), |rt| {
                (rt.workspace_index.clone(), rt.busy_banner.clone())
            });

        self.chat.update(cx, |chat, cx| {
            chat.set_session(session.clone(), cx);
        });
        self.composer.update(cx, |composer, cx| {
            composer.set_session(session.clone(), workspace_index.clone(), cx);
        });
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_workspace_index(workspace_index, cx);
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

        let (catalog_models, configured_providers, permission_rules, config_snapshot, busy_banner) = {
            let model = &session.read(cx).model;
            let banner = runtime_busy_banner.or_else(|| {
                model
                    .session_busy_error
                    .as_ref()
                    .zip(model.session_id)
                    .map(|(msg, sid)| (sid, msg.clone()))
            });
            (
                Arc::clone(&model.catalog_models),
                model.configured_providers.clone(),
                model.permission_rules.clone(),
                model.config_snapshot.clone(),
                banner,
            )
        };

        if !catalog_models.is_empty() || !configured_providers.is_empty() {
            self.app_state.update(cx, |state, cx| {
                state.set_catalog(catalog_models, configured_providers, permission_rules, cx);
            });
        }
        if let Some(snapshot) = config_snapshot {
            self.app_state.update(cx, |state, cx| {
                state.set_config_snapshot(snapshot, cx);
            });
        }

        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_session_busy_banner(busy_banner, cx);
        });

        if self.app_state.read(cx).active_modal.is_none() {
            self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
        }
    }

    fn send_to_active_bridge(&self, cmd: UiCommand, cx: &mut Context<Self>) {
        let switching_branch = matches!(cmd, UiCommand::SwitchGitBranch { .. });
        let dispatched = if let Some(runtime) = &self.runtime {
            match runtime.bridge.try_send(cmd) {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!(error = %err, "failed to dispatch UiCommand to session bridge");
                    false
                }
            }
        } else {
            false
        };

        if !dispatched && let Some(session) = self.active_session(cx) {
            session.update(cx, |vm, cx| {
                if switching_branch {
                    let _ = vm.apply_event(
                        BridgeEvent::GitBranchFinished(Err(
                            "Session unavailable. Reopen the project to try again.".into(),
                        )),
                        cx,
                    );
                    return;
                }
                let _ = vm.apply_event(
                    BridgeEvent::Notice {
                        text: "Session runtime is unavailable; try opening a new window."
                            .to_owned(),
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
        }
    }

    fn refresh_sidebar_sessions(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(rt)) = (self.session_store.clone(), self.tokio_runtime.as_ref())
        else {
            return;
        };

        let rx = spawn_tokio_oneshot(rt, async move {
            let items = store.list_recent(None, true, SIDEBAR_SESSION_LIMIT).await?;
            tokio::task::spawn_blocking(move || {
                let mut cache: std::collections::HashMap<PathBuf, PathBuf> =
                    std::collections::HashMap::new();
                items
                    .into_iter()
                    .map(|mut item| {
                        if let Some(ws) = item.workspace_root.take() {
                            let canonical = cache
                                .entry(ws.clone())
                                .or_insert_with(|| canonicalize_or_keep(ws))
                                .clone();
                            item.workspace_root = Some(canonical);
                        }
                        item
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|err| {
                SessionStoreError::Storage(format!(
                    "session workspace canonicalization failed: {err}"
                ))
            })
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
                    shell.open_or_switch_workspace(dir, window, cx);
                });
            }
        })
        .detach();
    }

    fn open_or_switch_workspace(
        &mut self,
        workspace: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = canonicalize_or_keep(workspace);
        let bridge_alive = self
            .runtime
            .as_ref()
            .is_some_and(|rt| !rt.bridge.is_closed());
        if canonical == self.workspace_root && bridge_alive {
            return;
        }
        self.switch_workspace(canonical, None, window, cx);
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
        let next = MedalTheme::resolve(preference, window.appearance());
        self.theme = next;
        cx.set_global(next);
        cx.refresh_windows();
        self.persist_preferences(cx);
    }

    fn sync_theme_for_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pref = self
            .preferences_path
            .as_ref()
            .and_then(|path| {
                cx.try_global::<SharedPreferencesRegistry>()
                    .and_then(|reg| reg.by_path.get(path))
                    .map(|entry| entry.preferences.theme)
            })
            .unwrap_or_else(|| self.app_state.read(cx).preferences.theme);
        if self.app_state.read(cx).preferences.theme != pref {
            self.app_state.update(cx, |state, _cx| {
                state.preferences.theme = pref;
            });
            self.last_persisted_preferences.theme = pref;
        }
        let next = MedalTheme::resolve(pref, window.appearance());
        if self.theme != next {
            self.theme = next;
            cx.set_global(next);
            cx.refresh_windows();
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

    #[allow(clippy::too_many_lines)]
    fn merge_into_shared_preferences(&mut self, cx: &mut Context<Self>) -> DesktopPreferences {
        let (local, local_prefs_rev) = {
            let state = self.app_state.read(cx);
            (state.preferences.clone(), state.prefs_rev)
        };
        let prev = &self.last_persisted_preferences;
        let Some(path) = self.preferences_path.clone() else {
            self.last_persisted_preferences = local.clone();
            self.last_persisted_prefs_rev = local_prefs_rev;
            return local;
        };
        let mut notify_peers = false;
        let merged = cx.update_global::<SharedPreferencesRegistry, _>(|reg, _cx| {
            let entry = reg.by_path.entry(path).or_insert_with(|| SharedPathPrefs {
                preferences: local.clone(),
                persist_gen: Arc::clone(&self.preferences_persist_gen),
                persist_lock: Arc::clone(&self.preferences_persist_lock),
            });
            let shared = &mut entry.preferences;
            if local.theme != prev.theme {
                shared.theme = local.theme;
            }
            if local.notifications_enabled != prev.notifications_enabled {
                shared.notifications_enabled = local.notifications_enabled;
                notify_peers = true;
            }
            if local.sidebar_visible != prev.sidebar_visible {
                shared.sidebar_visible = local.sidebar_visible;
            }
            if (local.sidebar_width - prev.sidebar_width).abs() > f32::EPSILON {
                shared.sidebar_width = local.sidebar_width;
            }
            if local.active_sidebar_tab != prev.active_sidebar_tab {
                shared.active_sidebar_tab = local.active_sidebar_tab;
            }
            if local.inspector_visible != prev.inspector_visible {
                shared.inspector_visible = local.inspector_visible;
            }
            if (local.inspector_width - prev.inspector_width).abs() > f32::EPSILON {
                shared.inspector_width = local.inspector_width;
            }
            if local.active_inspector_tab != prev.active_inspector_tab {
                shared.active_inspector_tab = local.active_inspector_tab;
            }
            if local.window_geometry != prev.window_geometry {
                shared.window_geometry = local.window_geometry;
            }
            if local.recent_workspaces != prev.recent_workspaces {
                let mut promoted: Vec<PathBuf> = local
                    .recent_workspaces
                    .iter()
                    .filter(|ws| !ws.as_os_str().is_empty() && !prev.recent_workspaces.contains(ws))
                    .cloned()
                    .collect();
                if let Some(head) = local.recent_workspaces.first()
                    && !head.as_os_str().is_empty()
                    && prev.recent_workspaces.first() != Some(head)
                    && !promoted.contains(head)
                {
                    promoted.insert(0, head.clone());
                }
                for ws in promoted.into_iter().rev() {
                    shared.recent_workspaces.retain(|e| e != &ws);
                    shared.recent_workspaces.insert(0, ws);
                }
                shared.recent_workspaces.truncate(20);
            }
            if local.collapsed_workspaces != prev.collapsed_workspaces {
                for added in &local.collapsed_workspaces {
                    if !prev.collapsed_workspaces.contains(added)
                        && !shared.collapsed_workspaces.contains(added)
                    {
                        shared.collapsed_workspaces.push(added.clone());
                    }
                }
                for removed in &prev.collapsed_workspaces {
                    if !local.collapsed_workspaces.contains(removed) {
                        shared.collapsed_workspaces.retain(|p| p != removed);
                    }
                }
            }
            if local.enabled_models != prev.enabled_models {
                for added in &local.enabled_models {
                    if !prev.enabled_models.contains(added)
                        && !shared.enabled_models.contains(added)
                    {
                        shared.enabled_models.push(added.clone());
                    }
                }
                for removed in &prev.enabled_models {
                    if !local.enabled_models.contains(removed) {
                        shared.enabled_models.retain(|m| m != removed);
                    }
                }
                notify_peers = true;
            }
            if local.last_session_by_workspace != prev.last_session_by_workspace {
                for (ws, sid) in &local.last_session_by_workspace {
                    if prev.last_session_by_workspace.get(ws) != Some(sid) {
                        shared.last_session_by_workspace.insert(ws.clone(), *sid);
                    }
                }
                for ws in prev.last_session_by_workspace.keys() {
                    if !local.last_session_by_workspace.contains_key(ws) {
                        shared.last_session_by_workspace.remove(ws);
                    }
                }
            }
            shared.clone()
        });
        self.last_persisted_preferences = merged.clone();
        self.last_persisted_prefs_rev = local_prefs_rev;
        self.app_state.update(cx, |state, _cx| {
            state.preferences = merged.clone();
        });
        if notify_peers {
            cx.refresh_windows();
        }
        merged
    }

    fn persist_preferences(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.preferences_path.clone() else {
            return;
        };
        if self.tokio_runtime.is_none() {
            return;
        }
        let prefs = self.merge_into_shared_preferences(cx);
        let Some(rt) = self.tokio_runtime.as_ref() else {
            return;
        };
        let write_gen = self.preferences_persist_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let latest_gen = Arc::clone(&self.preferences_persist_gen);
        let write_lock = Arc::clone(&self.preferences_persist_lock);
        drop(rt.spawn_blocking(move || {
            let _guard = write_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if latest_gen.load(Ordering::Acquire) != write_gen {
                return;
            }
            if let Err(err) = save_preferences(&path, &prefs) {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to persist desktop preferences"
                );
            }
        }));
    }

    fn persist_preferences_sync(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.preferences_path.clone() else {
            return;
        };
        let prefs = self.merge_into_shared_preferences(cx);
        let _ = self.preferences_persist_gen.fetch_add(1, Ordering::AcqRel);
        let _guard = self
            .preferences_persist_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(err) = save_preferences(&path, &prefs) {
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
                .composer
                .read(cx)
                .compact_editor()
                .read(cx)
                .is_composing()
            || self
                .composer
                .read(cx)
                .branch_editor()
                .read(cx)
                .is_composing()
            || self.sidebar.read(cx).has_composing_editor(cx)
            || self.approval_card.read(cx).is_composing(cx)
            || self.question_card.read(cx).is_composing(cx)
            || self.inspector.read(cx).has_composing_editor(cx)
            || self.modal_host.read(cx).has_composing_editor(cx)
    }

    fn is_secondary_editor_focused(&self, window: &Window, cx: &App) -> bool {
        self.composer
            .read(cx)
            .compact_editor()
            .read(cx)
            .is_focused(window)
            || self
                .composer
                .read(cx)
                .branch_editor()
                .read(cx)
                .is_focused(window)
            || self.sidebar.read(cx).has_focused_editor(window, cx)
            || self.approval_card.read(cx).has_focused_editor(window, cx)
            || self.question_card.read(cx).has_focused_editor(window, cx)
            || self.inspector.read(cx).has_focused_editor(window, cx)
    }

    fn can_run_global_shortcut(&self, cx: &App) -> bool {
        !self.is_any_editor_composing(cx) && self.app_state.read(cx).active_modal.is_none()
    }

    fn can_close_window_shortcut(&self, cx: &App) -> bool {
        !self.is_any_editor_composing(cx)
    }

    fn focus_default_target(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_session(cx).is_some() {
            self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
        } else {
            window.focus(&self.focus_handle);
        }
    }

    fn live_panel_widths(&self, window: &Window, cx: &App) -> (f32, f32) {
        let state = self.app_state.read(cx);
        let viewport_width = f32::from(window.viewport_size().width);
        let sidebar_width = crate::ui::sidebar::visible_sidebar_width(state, window);
        let inspector_width = clamp_inspector_resize_width(
            state.preferences.inspector_width,
            viewport_width,
            state.sidebar_open,
            sidebar_width,
        );
        (sidebar_width, inspector_width)
    }

    fn sync_inspector_live_width(&self, window: &Window, cx: &mut Context<Self>) {
        let (_sidebar_width, inspector_width) = self.live_panel_widths(window, cx);
        if (self.inspector.read(cx).width() - inspector_width).abs() > f32::EPSILON {
            self.inspector
                .update(cx, |insp, cx| insp.set_width(inspector_width, cx));
        }
    }

    fn clear_busy_banner(&mut self, cx: &mut Context<Self>) {
        if let Some(runtime) = &mut self.runtime {
            runtime.busy_banner = None;
        }
        if let Some(session) = self.active_session(cx) {
            session.update(cx, SessionViewModel::clear_session_busy_error);
        }
        self.sidebar
            .update(cx, |s, cx| s.set_session_busy_banner(None, cx));
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inspector_expanded {
            self.inspector_expanded = false;
            self.titlebar
                .update(cx, |tb, cx| tb.set_inspector_expanded(false, cx));
            self.inspector.update(cx, InspectorView::collapse);
            self.app_state
                .update(cx, |state, cx| state.set_sidebar_open(true, cx));
        } else {
            let had_sidebar_focus = self.sidebar.read(cx).has_focused_editor(window, cx);
            let now_open = self.app_state.update(cx, |state, cx| {
                state.toggle_sidebar(cx);
                state.sidebar_open
            });
            if !now_open {
                self.sidebar.update(cx, SidebarView::cancel_inline_input);
                if had_sidebar_focus {
                    self.focus_default_target(window, cx);
                }
            }
        }
        self.sync_inspector_live_width(window, cx);
        self.persist_preferences(cx);
    }

    fn toggle_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_session(cx).is_none() {
            return;
        }
        let now_open = self.app_state.update(cx, |state, cx| {
            state.toggle_inspector(cx);
            state.inspector_open
        });
        self.inspector
            .update(cx, |v, cx| v.set_drawer_visible(now_open, cx));
        if now_open {
            self.sync_inspector_live_width(window, cx);
            match self.inspector.read(cx).active_pane_kind() {
                InspectorPaneKind::Launcher => {
                    let from_turn = self
                        .active_session(cx)
                        .map_or(1, |s| s.read(cx).model.changes_from_turn.max(1));
                    self.send_to_active_bridge(UiCommand::RefreshChanges { from_turn }, cx);
                    self.send_to_active_bridge(UiCommand::RefreshGitOverview, cx);
                }
                InspectorPaneKind::Terminal => {
                    self.inspector.read(cx).focus_terminal(window, cx);
                    self.refresh_active_inspector_tab(InspectorTab::Terminal, cx);
                }
                InspectorPaneKind::Changes => {
                    self.refresh_active_inspector_tab(InspectorTab::Changes, cx);
                }
                InspectorPaneKind::Git => {
                    self.refresh_active_inspector_tab(InspectorTab::Git, cx);
                }
                InspectorPaneKind::FilePreview => {}
            }
        } else {
            self.inspector_expanded = false;
            self.titlebar
                .update(cx, |tb, cx| tb.set_inspector_expanded(false, cx));
            self.inspector.update(cx, InspectorView::collapse);
            self.focus_default_target(window, cx);
        }
        self.persist_preferences(cx);
    }

    fn open_inspector_tab(
        &mut self,
        tab: InspectorTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_session(cx).is_none() {
            return;
        }
        self.app_state.update(cx, |state, cx| {
            state.set_inspector_open(true, cx);
            state.set_inspector_tab(tab, cx);
        });
        self.inspector.update(cx, |insp, cx| {
            insp.set_drawer_visible(true, cx);
            insp.set_tab(tab, cx);
        });
        self.sync_inspector_live_width(window, cx);
        if tab == InspectorTab::Terminal {
            self.inspector.read(cx).focus_terminal(window, cx);
        }
        self.refresh_active_inspector_tab(tab, cx);
        self.persist_preferences(cx);
    }

    fn open_model_picker(&mut self, cx: &mut Context<Self>) {
        if self.active_session(cx).is_none() {
            return;
        }
        self.send_to_active_bridge(UiCommand::RefreshCatalog, cx);
        self.app_state.update(cx, |state, cx| {
            state.open_modal(ActiveModal::ModelPicker, cx);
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

    fn toggle_file_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inspector_expanded {
            self.inspector_expanded = false;
            self.titlebar
                .update(cx, |tb, cx| tb.set_inspector_expanded(false, cx));
            self.inspector.update(cx, InspectorView::collapse);
        }
        let had_sidebar_focus = self.sidebar.read(cx).has_focused_editor(window, cx);
        let (sidebar_open, current_tab) = {
            let state = self.app_state.read(cx);
            (state.sidebar_open, state.sidebar_tab)
        };
        let next_tab = if !sidebar_open || current_tab != SidebarTab::Files {
            SidebarTab::Files
        } else {
            SidebarTab::Threads
        };
        if next_tab != current_tab {
            self.sidebar.update(cx, SidebarView::cancel_inline_input);
            if had_sidebar_focus {
                self.focus_default_target(window, cx);
            }
        }
        self.app_state.update(cx, |state, cx| {
            state.set_sidebar_open(true, cx);
            state.set_sidebar_tab(next_tab, cx);
        });
        self.sync_inspector_live_width(window, cx);
        self.persist_preferences(cx);
    }

    fn trigger_workspace_index_refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(tokio_rt) = self.tokio_runtime.clone()
            && let Some(rt) = &mut self.runtime
            && let Some(idx) = &rt.workspace_index
        {
            let ready_rx = idx.refresh(&tokio_rt);
            rt.index_ready_task = Some(cx.spawn(async move |weak_shell, cx| {
                if ready_rx.recv().await.is_ok() {
                    let _ = weak_shell.update(cx, |shell, cx| {
                        shell.composer.update(cx, ComposerView::refresh_at_popup);
                        let idx = shell
                            .runtime
                            .as_ref()
                            .and_then(|rt| rt.workspace_index.clone());
                        shell
                            .sidebar
                            .update(cx, |sidebar, cx| sidebar.set_workspace_index(idx, cx));
                    });
                }
            }));
        }
    }

    fn open_file_in_inspector(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_session(cx).is_none() {
            return;
        }
        self.app_state.update(cx, |state, cx| {
            state.set_inspector_open(true, cx);
        });
        self.inspector.update(cx, |insp, cx| {
            insp.set_drawer_visible(true, cx);
            insp.open_file_preview(path, cx);
        });
        self.sync_inspector_live_width(window, cx);
        self.persist_preferences(cx);
    }

    fn reveal_path_in_os(&self, path: &Path, cx: &mut Context<Self>) {
        let workspace_root = self.workspace_root.clone();
        let target = path.to_path_buf();
        let task = cx
            .background_executor()
            .spawn(async move { reveal_in_file_manager_blocking(&workspace_root, &target) });
        cx.spawn(async move |weak_shell, cx| {
            if let Err(err) = task.await {
                let _ = weak_shell.update(cx, |shell, cx| {
                    shell.push_active_notice(err, true, cx);
                });
            }
        })
        .detach();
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
            TitlebarEvent::ToggleSidebar => self.toggle_sidebar(window, cx),
            TitlebarEvent::NewSession if self.active_session(cx).is_none() => {
                Self::open_workspace_folder_picker(window, cx);
            }
            TitlebarEvent::NewSession => self.start_new_chat_in_window(window, cx),
            TitlebarEvent::ToggleInspector => self.toggle_inspector(window, cx),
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
            SidebarEvent::NewSession if self.active_session(cx).is_none() => {
                Self::open_workspace_folder_picker(window, cx);
            }
            SidebarEvent::NewSession => self.start_new_chat_in_window(window, cx),
            SidebarEvent::NewSessionInWorkspace(ws) => {
                let canonical = canonicalize_or_keep(ws);
                let bridge_alive = self
                    .runtime
                    .as_ref()
                    .is_some_and(|rt| !rt.bridge.is_closed());
                if canonical == self.workspace_root && bridge_alive {
                    self.start_new_chat(cx);
                } else if canonical.is_dir() {
                    self.clear_busy_banner(cx);
                    self.switch_workspace(canonical, None, window, cx);
                } else {
                    self.push_active_notice(
                        format!("Folder not found: {}", canonical.display()),
                        true,
                        cx,
                    );
                }
            }
            SidebarEvent::OpenSession { id, workspace } => {
                let bridge_alive = self
                    .runtime
                    .as_ref()
                    .is_some_and(|rt| !rt.bridge.is_closed());
                if bridge_alive
                    && self
                        .active_session(cx)
                        .is_some_and(|s| s.read(cx).model.session_id == Some(id))
                {
                    return;
                }

                // If another open window already owns this session, activate/focus that window
                // cleanly rather than colliding with its JSONL write lock (`SessionBusy`).
                let other_window = cx
                    .try_global::<WindowRegistry>()
                    .and_then(|reg| reg.find_window_by_session(id))
                    .filter(|&wid| wid != self.window_id);
                if let Some(target_wid) = other_window {
                    if WindowRegistry::activate_window(target_wid, cx) {
                        return;
                    }
                    cx.update_global::<WindowRegistry, _>(|reg, _cx| {
                        let _ = reg.unregister(target_wid);
                    });
                }

                let target_workspace = workspace.or_else(|| {
                    self.app_state
                        .read(cx)
                        .sessions
                        .iter()
                        .find(|item| item.id == id)
                        .and_then(|item| item.workspace_root.clone())
                });

                if let Some(ws) = target_workspace {
                    let canonical = canonicalize_or_keep(ws);
                    if !canonical.is_dir() {
                        // Never silently resume a session from a deleted/moved project inside
                        // another workspace's sandbox and NativeHost.
                        let msg = format!(
                            "Cannot open session: project folder not found ({})",
                            canonical.display()
                        );
                        self.sidebar.update(cx, |s, cx| {
                            s.set_session_busy_banner(Some((id, msg.clone())), cx);
                        });
                        self.push_active_notice(msg, true, cx);
                        return;
                    }
                    if canonical != self.workspace_root || !bridge_alive {
                        self.clear_busy_banner(cx);
                        self.switch_workspace(canonical, Some(id), window, cx);
                        return;
                    }
                } else if !bridge_alive {
                    // Unbound landing window clicking a legacy session with no recorded workspace:
                    // prompt the user to pick a project folder instead of silently dropping it.
                    Self::open_workspace_folder_picker(window, cx);
                    return;
                }

                self.clear_busy_banner(cx);
                self.send_to_active_bridge(UiCommand::SwitchSession { target: Some(id) }, cx);
            }
            SidebarEvent::RenameSession { id, title } => {
                if self
                    .active_session(cx)
                    .is_some_and(|s| s.read(cx).model.session_id == Some(id))
                {
                    self.send_to_active_bridge(UiCommand::RenameSession { title }, cx);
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
                let workspace = self
                    .app_state
                    .read(cx)
                    .sessions
                    .iter()
                    .find(|item| item.id == id)
                    .and_then(|item| item.workspace_root.clone())
                    .map(canonicalize_or_keep)
                    .filter(|path| path.is_dir())
                    .unwrap_or_else(|| self.workspace_root.clone());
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
            SidebarEvent::RefreshSessions => {
                self.clear_busy_banner(cx);
                self.refresh_sidebar_sessions(cx);
            }
            SidebarEvent::OpenSettings(section) => self.open_settings_section(section, cx),
            SidebarEvent::OpenFile(path) => {
                self.open_file_in_inspector(path, window, cx);
            }
            SidebarEvent::ReferencePathInChat {
                path,
                relative_path,
                is_dir,
            } => {
                if self.active_session(cx).is_none() {
                    return;
                }
                if !is_dir && is_image_extension(&path) {
                    self.composer.update(cx, |composer, cx| {
                        composer.attach_paths(&[path], cx);
                        composer.focus_editor(window, cx);
                    });
                } else {
                    self.composer.update(cx, |composer, cx| {
                        composer.insert_at_reference(&relative_path, is_dir, window, cx);
                    });
                }
            }
            SidebarEvent::RequestDeletePath {
                path,
                relative_path,
                is_dir,
            } => {
                self.app_state.update(cx, |state, cx| {
                    state.open_modal(
                        ActiveModal::Confirm(ConfirmAction::DeleteWorkspacePath {
                            path,
                            relative_path,
                            is_dir,
                        }),
                        cx,
                    );
                });
            }
            SidebarEvent::PathCreated { path, is_dir } => {
                self.trigger_workspace_index_refresh(cx);
                if !is_dir {
                    self.open_file_in_inspector(path, window, cx);
                }
            }
            SidebarEvent::PathRenamed {
                old_path, new_path, ..
            } => {
                self.trigger_workspace_index_refresh(cx);
                self.inspector.update(cx, |insp, cx| {
                    insp.handle_file_renamed(&old_path, &new_path, cx);
                });
            }
            SidebarEvent::RefreshGitOverview => {
                if self.active_session(cx).is_some() {
                    self.send_to_active_bridge(UiCommand::RefreshGitOverview, cx);
                }
            }
        }
    }

    fn handle_chat_event(
        &mut self,
        event: ChatViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ChatViewEvent::StarterPrompt(text) => {
                self.send_prompt(text, Vec::new(), cx);
            }
            ChatViewEvent::OpenModelsSettings => {
                self.open_settings_section(SettingsSection::Models, cx);
            }
            ChatViewEvent::OpenChangesInspector => {
                self.open_inspector_tab(InspectorTab::Changes, window, cx);
            }
            ChatViewEvent::Edit(_) | ChatViewEvent::Rewind(..)
                if !self.composer.read(cx).editor().read(cx).text().is_empty() =>
            {
                self.push_active_notice(
                    "Save or clear the current draft before editing a previous turn.".into(),
                    false,
                    cx,
                );
            }
            ChatViewEvent::Edit(text) => {
                if let Some(session) = self.active_session(cx) {
                    session.update(cx, |vm, cx| vm.set_composer_prefill(Some(text), cx));
                    self.composer
                        .update(cx, |view, cx| view.focus_editor(window, cx));
                }
            }
            ChatViewEvent::Rewind(id, restore_files) => {
                let Some(session) = self.active_session(cx) else {
                    return;
                };
                let model = &session.read(cx).model;
                if model.is_busy || (restore_files && model.policy_mode == PolicyMode::Plan) {
                    return;
                }
                let Some(point) = model
                    .rewind_points
                    .iter()
                    .find(|p| p.user_entry_id == id && p.parent_entry_id.is_some())
                    .cloned()
                else {
                    return;
                };
                if restore_files {
                    self.handle_inspector_event(
                        InspectorEvent::RequestConfirm(ConfirmAction::RewindWithRestore { point }),
                        window,
                        cx,
                    );
                } else {
                    self.send_to_active_bridge(
                        UiCommand::Rewind {
                            point,
                            restore_files,
                        },
                        cx,
                    );
                    self.composer
                        .update(cx, |view, cx| view.focus_editor(window, cx));
                }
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
                    let is_prompt = matches!(cmd, UiCommand::Prompt { .. });
                    let snapshot = session.update(cx, |vm, cx| {
                        let _ = vm.submit_user_prompt(text.clone(), attachments, cx);
                        if is_prompt && !vm.model.is_busy {
                            vm.model.is_busy = true;
                            vm.model.recompute_tab_status();
                        }
                        vm.model.tab_meta_snapshot()
                    });
                    if let Some(active_tab) = self.app_state.read(cx).active_tab {
                        self.app_state.update(cx, |state, cx| {
                            state.sync_tab_from_snapshot(active_tab, &snapshot, false, cx);
                        });
                    }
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
            ComposerEvent::OpenProject => Self::open_workspace_folder_picker(window, cx),
            ComposerEvent::OpenModelsSettings => {
                self.open_settings_section(SettingsSection::Models, cx);
            }
            ComposerEvent::SelectPolicyMode(mode) => self.request_policy_mode(mode, cx),
            ComposerEvent::CyclePolicyMode => self.cycle_policy_mode(cx),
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
        let snapshot = session.read(cx).tab_meta_snapshot();
        self.app_state.update(cx, |state, cx| {
            state.sync_tab_from_snapshot(active_tab, &snapshot, false, cx);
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
                    let snapshot = session.read(cx).tab_meta_snapshot();
                    self.app_state.update(cx, |state, cx| {
                        state.sync_tab_from_snapshot(active_tab, &snapshot, false, cx);
                    });
                }
                self.send_to_active_bridge(UiCommand::AnswerQuestion { call_id, response }, cx);
            }
        }
    }

    fn handle_inspector_event(
        &mut self,
        event: InspectorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                // Git and Terminal request their own refresh on a tab click.
                if tab == InspectorTab::Changes {
                    self.refresh_active_inspector_tab(tab, cx);
                }
                self.persist_preferences(cx);
            }
            InspectorEvent::Expand(expanded) => {
                self.inspector_expanded = expanded;
                self.titlebar
                    .update(cx, |tb, cx| tb.set_inspector_expanded(expanded, cx));
                cx.notify();
            }
            InspectorEvent::Close => {
                self.inspector_expanded = false;
                self.titlebar
                    .update(cx, |tb, cx| tb.set_inspector_expanded(false, cx));
                self.inspector.update(cx, |insp, cx| {
                    insp.collapse(cx);
                    insp.set_drawer_visible(false, cx);
                });
                self.app_state.update(cx, |state, cx| {
                    state.set_inspector_open(false, cx);
                });
                self.persist_preferences(cx);
            }
            InspectorEvent::ReferencePathInChat { relative_path, .. } => {
                if self.inspector_expanded {
                    self.inspector_expanded = false;
                    self.titlebar
                        .update(cx, |tb, cx| tb.set_inspector_expanded(false, cx));
                    self.inspector.update(cx, InspectorView::collapse);
                    cx.notify();
                }
                self.composer.update(cx, |composer, cx| {
                    composer.insert_at_reference(&relative_path, false, window, cx);
                });
            }
            InspectorEvent::AttachFile(path) => {
                if self.inspector_expanded {
                    self.inspector_expanded = false;
                    self.titlebar
                        .update(cx, |tb, cx| tb.set_inspector_expanded(false, cx));
                    self.inspector.update(cx, InspectorView::collapse);
                    cx.notify();
                }
                self.composer.update(cx, |composer, cx| {
                    composer.attach_paths(&[path], cx);
                    composer.focus_editor(window, cx);
                });
            }
            InspectorEvent::RevealInFileManager(path) => {
                self.reveal_path_in_os(&path, cx);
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
                let open_in_any_window = self
                    .active_session(cx)
                    .is_some_and(|s| s.read(cx).model.session_id == Some(session_id))
                    || cx
                        .try_global::<WindowRegistry>()
                        .and_then(|reg| reg.find_window_by_session(session_id))
                        .is_some();
                if open_in_any_window {
                    let s = session_id.to_string();
                    let short = &s[..s.len().min(8)];
                    self.sidebar.update(cx, |sidebar, cx| {
                        sidebar.set_session_busy_banner(
                            Some((
                                session_id,
                                format!(
                                    "Session {short} is currently open in a window; switch away or close it before deleting."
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
            ModalEvent::DeleteWorkspacePath(path) => {
                self.delete_workspace_path(path, cx);
            }
            ModalEvent::Close => {
                if self.app_state.read(cx).prefs_rev != self.last_persisted_prefs_rev {
                    self.persist_preferences(cx);
                }
                if self.app_state.read(cx).active_modal.is_none() {
                    self.focus_default_target(window, cx);
                }
            }
        }
    }

    fn delete_workspace_path(&self, path: PathBuf, cx: &mut Context<Self>) {
        let workspace_root = self.workspace_root.clone();
        let expected_root = workspace_root.clone();
        let target_for_bg = path.clone();
        let task = cx
            .background_executor()
            .spawn(async move { delete_entry_blocking(&workspace_root, &target_for_bg) });
        cx.spawn(async move |weak_shell, cx| {
            let result = task.await;
            let _ = weak_shell.update(cx, |shell, cx| {
                if shell.workspace_root != expected_root {
                    return;
                }
                match result {
                    Ok(()) => {
                        shell.sidebar.update(cx, |sidebar, cx| {
                            sidebar.handle_path_deleted(&path, cx);
                        });
                        shell.inspector.update(cx, |insp, cx| {
                            insp.handle_path_deleted(&path, cx);
                        });
                        shell.trigger_workspace_index_refresh(cx);
                        shell.send_to_active_bridge(UiCommand::RefreshGitOverview, cx);
                    }
                    Err(err) => {
                        shell.push_active_notice(
                            format!("Failed to delete '{}': {err}", path.display()),
                            true,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    // --- Interactive Drag-Resize Handlers ---

    fn on_shell_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.active_resize else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.active_resize = None;
            self.persist_preferences(cx);
            cx.notify();
            return;
        }
        let current_x = f32::from(event.position.x);
        let viewport_width = f32::from(window.viewport_size().width);
        let (live_sidebar, live_inspector) = self.live_panel_widths(window, cx);
        let (sidebar_open, inspector_visible) = {
            let state = self.app_state.read(cx);
            (
                state.sidebar_open,
                state.inspector_open && state.active_tab.is_some(),
            )
        };
        match drag {
            ResizeDrag::Sidebar {
                start_x,
                start_width,
            } => {
                let next_width = clamp_sidebar_resize_width(
                    start_width + (current_x - start_x),
                    viewport_width,
                    inspector_visible,
                    live_inspector,
                );
                self.app_state
                    .update(cx, |state, cx| state.set_sidebar_width(next_width, cx));
            }
            ResizeDrag::Inspector {
                start_x,
                start_width,
            } => {
                let next_width = clamp_inspector_resize_width(
                    start_width + (start_x - current_x),
                    viewport_width,
                    sidebar_open,
                    live_sidebar,
                );
                self.app_state
                    .update(cx, |state, cx| state.set_inspector_width(next_width, cx));
                self.inspector
                    .update(cx, |insp, cx| insp.set_width(next_width, cx));
            }
        }
    }

    fn on_shell_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_resize.take().is_some() {
            self.persist_preferences(cx);
            cx.notify();
        }
    }

    fn render_resize_handle(
        &self,
        id: &'static str,
        is_sidebar: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let is_dragging = matches!(
            (is_sidebar, self.active_resize),
            (true, Some(ResizeDrag::Sidebar { .. })) | (false, Some(ResizeDrag::Inspector { .. }))
        );
        let idle_bg = if is_dragging {
            theme.accent.opacity(0.6)
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let hover_bg = theme.accent.opacity(0.45);

        div()
            .id(id)
            .debug_selector(move || id.into())
            .w(px(RESIZE_HANDLE_WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(idle_bg)
            .cursor(CursorStyle::ResizeLeftRight)
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let viewport_width = f32::from(window.viewport_size().width);
                    let (live_sidebar, live_inspector) = this.live_panel_widths(window, cx);
                    let (sidebar_open, inspector_visible) = {
                        let state = this.app_state.read(cx);
                        (
                            state.sidebar_open,
                            state.inspector_open && state.active_tab.is_some(),
                        )
                    };
                    if ev.click_count == 2 {
                        this.active_resize = None;
                        if is_sidebar {
                            let reset = clamp_sidebar_resize_width(
                                metrics::SIDEBAR_DEFAULT_WIDTH,
                                viewport_width,
                                inspector_visible,
                                live_inspector,
                            );
                            this.app_state.update(cx, |state, cx| {
                                state.set_sidebar_width(reset, cx);
                            });
                        } else {
                            let reset = clamp_inspector_resize_width(
                                metrics::INSPECTOR_DEFAULT_WIDTH,
                                viewport_width,
                                sidebar_open,
                                live_sidebar,
                            );
                            this.app_state.update(cx, |state, cx| {
                                state.set_inspector_width(reset, cx);
                            });
                            this.inspector.update(cx, |insp, cx| {
                                insp.set_width(reset, cx);
                            });
                        }
                        this.persist_preferences(cx);
                        cx.notify();
                        return;
                    }
                    let start_x = f32::from(ev.position.x);
                    this.active_resize = Some(if is_sidebar {
                        ResizeDrag::Sidebar {
                            start_x,
                            start_width: live_sidebar,
                        }
                    } else {
                        ResizeDrag::Inspector {
                            start_x,
                            start_width: live_inspector,
                        }
                    });
                    cx.notify();
                }),
            )
    }

    // --- Keyboard Shortcut & Action Handlers ---

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_any_editor_composing(cx) {
            return;
        }

        let mods = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();

        if key == "escape" && !mods.platform && !mods.control && !mods.alt && !mods.shift {
            self.handle_escape_key(window, cx);
        }
    }

    fn handle_escape_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.app_state.read(cx).active_modal.is_some() {
            if self.modal_host.read(cx).can_dismiss(cx) {
                cx.stop_propagation();
                self.app_state.update(cx, AppState::close_modal);
                if self.app_state.read(cx).prefs_rev != self.last_persisted_prefs_rev {
                    self.persist_preferences(cx);
                }
                self.focus_default_target(window, cx);
            }
            return;
        }
        if self.active_session(cx).is_none() {
            return;
        }
        if self.composer.update(cx, ComposerView::close_context) {
            self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
            cx.stop_propagation();
            return;
        }
        if self.composer.update(cx, ComposerView::close_branch) {
            self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
            cx.stop_propagation();
            return;
        }
        if self.composer.read(cx).is_policy_menu_open() {
            cx.stop_propagation();
            self.composer.update(cx, ComposerView::close_policy_menu);
            return;
        }
        if self.composer.update(cx, ComposerView::close_model_menu) {
            self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
            cx.stop_propagation();
            return;
        }
        if self.composer.update(cx, ComposerView::close_effort_menu) {
            self.composer.update(cx, |c, cx| c.focus_editor(window, cx));
            cx.stop_propagation();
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

    fn render_center_stage(&self, theme: &MedalTheme, cx: &Context<Self>) -> gpui::Div {
        let has_approval = self.approval_card.read(cx).has_pending(cx);
        let has_question = self.question_card.read(cx).has_pending(cx);

        let mut center_stage = div()
            .flex_1()
            .min_w(px(metrics::CHAT_MIN_WIDTH))
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.bg_canvas)
            .overflow_hidden()
            .child(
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
        center_stage.child(self.composer.clone())
    }

    fn project_picker(&self, theme: &MedalTheme, cx: &Context<Self>) -> gpui::Div {
        let primary_hover = theme.accent_hover;
        let primary_active = theme.accent.opacity(0.86);
        let mut choices = div()
            .w_full()
            .max_w(px(440.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(26.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Open a project"),
            )
            .child(
                div()
                    .text_color(theme.text_secondary)
                    .child("Choose a folder to start a chat or open a terminal."),
            )
            .child(
                div()
                    .id("pick-workspace")
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .h(px(36.0))
                    .px(MedalTheme::space_4())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.accent)
                    .text_color(theme.text_inverse)
                    .text_size(MedalTheme::text_md())
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(move |s| s.bg(primary_hover))
                    .active(move |s| s.bg(primary_active))
                    .on_click(cx.listener(|_, _, window, cx| {
                        Self::open_workspace_folder_picker(window, cx);
                    }))
                    .child(icons::icon_sm(IconName::FolderOpen, theme.text_inverse))
                    .child("Open folder…"),
            );
        for (i, path) in self
            .app_state
            .read(cx)
            .preferences
            .recent_workspaces
            .iter()
            .filter(|p| p.parent().is_some())
            .take(4)
            .enumerate()
        {
            let label = path.display().to_string();
            let path = path.clone();
            let hover = theme.bg_surface_hover;
            choices = choices.child(
                div()
                    .id(("recent-project", i))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .rounded_md()
                    .px(px(10.0))
                    .py(px(8.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if path.is_dir() {
                            this.open_or_switch_workspace(path.clone(), window, cx);
                        } else {
                            Self::open_workspace_folder_picker(window, cx);
                        }
                    }))
                    .child(icons::icon_sm(IconName::Folder, theme.text_secondary))
                    .child(div().flex_1().min_w_0().truncate().child(label)),
            );
        }
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.))
            .debug_selector(|| "project-picker".into())
            .child(choices)
    }

    fn render_body_row(&self, theme: &MedalTheme, cx: &Context<Self>) -> gpui::Div {
        let (sidebar_open, inspector_open) = {
            let state = self.app_state.read(cx);
            (state.sidebar_open, state.inspector_open)
        };

        let mut body_row = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden();

        if inspector_open && self.inspector_expanded && self.active_session(cx).is_some() {
            return body_row.child(self.inspector.clone());
        }
        if sidebar_open {
            body_row = body_row
                .child(self.sidebar.clone())
                .child(self.render_resize_handle("shell-resize-sidebar", true, theme, cx));
        }

        if self.active_session(cx).is_none() {
            return body_row.child(self.project_picker(theme, cx));
        }
        body_row = body_row.child(self.render_center_stage(theme, cx));

        if inspector_open {
            body_row = body_row
                .child(self.render_resize_handle("shell-resize-inspector", false, theme, cx))
                .child(self.inspector.clone());
        }

        body_row
    }
    fn sync_shared_preferences_into_window(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.preferences_path.as_ref()
            && let Some((shared_theme, shared_notif, shared_enabled_models)) = cx
                .try_global::<SharedPreferencesRegistry>()
                .and_then(|reg| reg.by_path.get(path))
                .map(|entry| {
                    (
                        entry.preferences.theme,
                        entry.preferences.notifications_enabled,
                        entry.preferences.enabled_models.clone(),
                    )
                })
        {
            let local_prefs = &self.app_state.read(cx).preferences;
            if local_prefs.theme != shared_theme
                || local_prefs.notifications_enabled != shared_notif
                || local_prefs.enabled_models != shared_enabled_models
            {
                let next_rev = self.app_state.update(cx, |state, _cx| {
                    state.preferences.theme = shared_theme;
                    state.preferences.notifications_enabled = shared_notif;
                    state
                        .preferences
                        .enabled_models
                        .clone_from(&shared_enabled_models);
                    state.prefs_rev = state.prefs_rev.wrapping_add(1);
                    state.prefs_rev
                });
                self.last_persisted_preferences.theme = shared_theme;
                self.last_persisted_preferences.notifications_enabled = shared_notif;
                self.last_persisted_preferences.enabled_models = shared_enabled_models;
                self.last_persisted_prefs_rev = next_rev;
            }
        }
    }
}

impl Render for MainShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_shared_preferences_into_window(cx);
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or(self.theme);
        self.theme = theme;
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
            .on_mouse_move(cx.listener(Self::on_shell_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_shell_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_shell_mouse_up))
            .on_action(cx.listener(|this, _: &actions::NewChat, window, cx| {
                if this.can_run_global_shortcut(cx) {
                    if this.active_session(cx).is_none() {
                        Self::open_workspace_folder_picker(window, cx);
                    } else {
                        this.start_new_chat_in_window(window, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &actions::NewWindow, _window, cx| {
                if this.can_run_global_shortcut(cx) {
                    this.open_new_window(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &actions::CloseWindow, window, cx| {
                if this.can_close_window_shortcut(cx) {
                    this.close_current_window(window, cx);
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
            .on_action(cx.listener(|this, _: &actions::ToggleSidebar, window, cx| {
                if this.can_run_global_shortcut(cx) {
                    this.toggle_sidebar(window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &actions::ToggleInspector, window, cx| {
                    if this.can_run_global_shortcut(cx) {
                        this.toggle_inspector(window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &actions::OpenSettings, _window, cx| {
                if this.can_run_global_shortcut(cx) {
                    this.open_settings_section(SettingsSection::Appearance, cx);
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
                cx.listener(|this, _: &actions::ToggleFileManager, window, cx| {
                    if this.can_run_global_shortcut(cx) {
                        this.toggle_file_manager(window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::CyclePolicyMode, window, cx| {
                    if this.can_run_global_shortcut(cx)
                        && !this.is_secondary_editor_focused(window, cx)
                    {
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

/// Clamp a sidebar resize width against the live viewport width, [`metrics::CHAT_MIN_WIDTH`], and
/// any currently visible right inspector drawer width so the chat pane never shrinks below minimum.
pub(crate) fn clamp_sidebar_resize_width(
    requested: f32,
    viewport_width: f32,
    inspector_visible: bool,
    live_inspector_width: f32,
) -> f32 {
    let requested = if requested.is_finite() {
        requested
    } else {
        metrics::SIDEBAR_DEFAULT_WIDTH
    };
    let max_width = if viewport_width.is_finite() && viewport_width > 0.0 {
        let reserved_inspector = if inspector_visible {
            live_inspector_width.clamp(metrics::INSPECTOR_MIN_WIDTH, metrics::INSPECTOR_MAX_WIDTH)
                + RESIZE_HANDLE_WIDTH
        } else {
            0.0
        };
        let available =
            viewport_width - reserved_inspector - metrics::CHAT_MIN_WIDTH - RESIZE_HANDLE_WIDTH;
        available.clamp(metrics::SIDEBAR_MIN_WIDTH, SIDEBAR_RESIZE_MAX_WIDTH)
    } else {
        SIDEBAR_RESIZE_MAX_WIDTH
    };
    requested.clamp(metrics::SIDEBAR_MIN_WIDTH, max_width)
}

/// Clamp an inspector resize width against the live viewport width, [`metrics::CHAT_MIN_WIDTH`],
/// and any currently visible left sidebar width so the chat pane never shrinks below minimum.
pub(crate) fn clamp_inspector_resize_width(
    requested: f32,
    viewport_width: f32,
    sidebar_open: bool,
    live_sidebar_width: f32,
) -> f32 {
    let requested = if requested.is_finite() {
        requested
    } else {
        metrics::INSPECTOR_DEFAULT_WIDTH
    };
    let max_width = if viewport_width.is_finite() && viewport_width > 0.0 {
        let reserved_sidebar = if sidebar_open {
            live_sidebar_width.clamp(metrics::SIDEBAR_MIN_WIDTH, SIDEBAR_RESIZE_MAX_WIDTH)
                + RESIZE_HANDLE_WIDTH
        } else {
            0.0
        };
        let available =
            viewport_width - reserved_sidebar - metrics::CHAT_MIN_WIDTH - RESIZE_HANDLE_WIDTH;
        available.clamp(metrics::INSPECTOR_MIN_WIDTH, metrics::INSPECTOR_MAX_WIDTH)
    } else {
        metrics::INSPECTOR_MAX_WIDTH
    };
    requested.clamp(metrics::INSPECTOR_MIN_WIDTH, max_width)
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
        _ws: tempfile::TempDir,
        ws2: tempfile::TempDir,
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
        let ws2 = tempdir();
        assert!(ws2.is_ok(), "failed to create second workspace tempdir");
        let ws2 = ws2.ok()?;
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
            _ws: ws,
            ws2,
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
    fn switch_workspace_and_shutdown_retain_and_prune_closing_bridges(cx: &mut TestAppContext) {
        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            ws2,
            rt,
            shell,
            vcx,
            captured_bridges,
            ..
        } = fixture;

        wait_until(vcx, "initial session opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|session| session.read(cx).model.session_id.is_some())
            })
        });

        // Switching workspace gracefully shuts down the first bridge and replaces the single
        // active session.
        shell.update_in(vcx, |s, window, cx| {
            s.switch_workspace(ws2.path().to_path_buf(), None, window, cx);
        });
        wait_until(vcx, "switched workspace session opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|session| session.read(cx).model.session_id.is_some())
            })
        });

        let shutdown_bridges = shell.update(vcx, |s, _cx| {
            s.shutdown_session();
            let bridges = s.take_all_bridges_for_shutdown();
            assert!(
                s.closing_bridges.is_empty(),
                "take_all_bridges_for_shutdown must drain retained closing bridges"
            );
            bridges
        });

        rt.handle().block_on(async {
            for bridge in &shutdown_bridges {
                let _ =
                    tokio::time::timeout(QUIT_SHUTDOWN_TIMEOUT, bridge.shutdown_and_wait()).await;
            }
        });

        let all_bridges = captured_bridges
            .lock()
            .map_or_else(|_| Vec::new(), |list| list.clone());
        assert_eq!(all_bridges.len(), 2);
        for bridge in &all_bridges {
            assert!(
                bridge.is_closed(),
                "all bridges must be fully closed after quit drain"
            );
        }

        shell.update(vcx, |s, _cx| {
            for bridge in &all_bridges {
                s.track_closing_bridge(bridge.clone().into_shutdown_handle());
            }
            assert_eq!(s.closing_bridges.len(), 0);
        });
    }

    #[gpui::test]
    fn unbound_window_does_not_launch_a_session_or_select_root(cx: &mut TestAppContext) {
        let (shell, vcx) = cx.add_window_view(|window, cx| {
            MainShell::new_internal(
                DesktopPreferences {
                    recent_workspaces: vec![PathBuf::from("/")],
                    ..Default::default()
                },
                None,
                None,
                Rc::new(|_, _, _| panic!("unexpected session")),
                None,
                None,
                window,
                cx,
            )
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("project-picker").is_some());
        shell.read_with(vcx, |s, cx| {
            assert!(s.active_session(cx).is_none());
            assert!(s.runtime.is_none());
        });
    }

    #[gpui::test]
    fn narrow_window_keeps_composer_controls_visible_with_both_panels(cx: &mut TestAppContext) {
        let TestShellFixture {
            _ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = setup_test_shell(cx).unwrap();
        vcx.simulate_resize(size(
            px(metrics::WINDOW_MIN_WIDTH),
            px(metrics::WINDOW_MIN_HEIGHT),
        ));
        shell.update(vcx, |s, cx| {
            s.app_state.update(cx, |state, cx| {
                state.set_sidebar_open(true, cx);
                state.set_inspector_open(true, cx);
            });
        });
        vcx.run_until_parked();
        let drawer = vcx.debug_bounds("inspector-drawer").unwrap();
        let mode = vcx.debug_bounds("composer-mode").unwrap();
        let model = vcx.debug_bounds("composer-model").unwrap();
        let effort = vcx.debug_bounds("composer-effort").unwrap();
        let context = vcx.debug_bounds("composer-context").unwrap();
        assert!(
            drawer.right() <= px(metrics::WINDOW_MIN_WIDTH),
            "{drawer:?}"
        );
        assert!(model.size.width >= px(48.), "{model:?}");
        assert!(
            mode.right() <= model.left()
                && model.right() <= effort.left()
                && effort.right() <= context.left()
        );
        assert!(context.right() < drawer.left());
        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[gpui::test]
    fn composer_footer_keeps_long_names_separate_from_clickable_usage(cx: &mut TestAppContext) {
        let fixture = setup_test_shell(cx).unwrap();
        let TestShellFixture {
            _ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = fixture;
        vcx.simulate_resize(size(
            px(metrics::WINDOW_MIN_WIDTH),
            px(metrics::WINDOW_MIN_HEIGHT),
        ));
        wait_until(vcx, "context status", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|v| v.read(cx).model.status.is_some())
            })
        });
        shell.update(vcx, |s, cx| {
            s.app_state.update(cx, |state, cx| {
                state.set_sidebar_open(true, cx);
                state.set_inspector_open(true, cx);
            });
            s.active_session(cx).unwrap().update(cx, |vm, cx| {
                vm.model.git_branch =
                    Some("feature/very-long-branch-name-to-check-ellipsis".into());
                vm.model.workspace_root =
                    PathBuf::from("/tmp/very-long-project-name-for-the-narrowest-window");
                cx.notify();
            });
        });
        vcx.run_until_parked();
        let project = vcx.debug_bounds("composer-project").unwrap();
        let branch = vcx.debug_bounds("composer-branch").unwrap();
        assert!(vcx.debug_bounds("composer-tokens").is_none());
        assert_eq!(project.center().y, branch.center().y);
        assert!(project.right() < branch.left());
        assert!(branch.right() < vcx.debug_bounds("inspector-drawer").unwrap().left());
        let context = vcx.debug_bounds("composer-context").unwrap();
        vcx.simulate_click(context.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(shell.read_with(vcx, |s, cx| s.composer.read(cx).context_open));
        vcx.simulate_click(context.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!shell.read_with(vcx, |s, cx| s.composer.read(cx).context_open));
        vcx.simulate_click(branch.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(shell.read_with(vcx, |s, cx| s.composer.read(cx).is_branch_menu_open()));
        assert_ne!(
            shell.read_with(vcx, |s, cx| s.inspector.read(cx).active_tab()),
            InspectorTab::Git
        );
        let branch_popup = vcx.debug_bounds("branch-popover").unwrap();
        assert!(
            branch_popup.bottom() <= branch.top(),
            "{branch_popup:?} {branch:?}"
        );
        assert!(vcx.debug_bounds("titlebar-session-title").is_some());
        assert!(vcx.debug_bounds("titlebar-workspace-badge").is_none());
        assert!(vcx.debug_bounds("titlebar-git-branch").is_none());
        vcx.simulate_click(branch.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!shell.read_with(vcx, |s, cx| s.composer.read(cx).is_branch_menu_open()));
        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[gpui::test]
    #[allow(clippy::too_many_lines)]
    fn composer_popover_turn_hover_and_settings_scroll_are_independent(cx: &mut TestAppContext) {
        let TestShellFixture {
            _ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = setup_test_shell(cx).unwrap();
        wait_until(vcx, "session ready", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx).is_some_and(|v| {
                    let model = &v.read(cx).model;
                    model.session_id.is_some() && model.provider_ready
                })
            })
        });
        let button = vcx.debug_bounds("composer-context").unwrap();
        for selector in ["composer-mode", "composer-model", "composer-effort"] {
            let control = vcx.debug_bounds(selector).unwrap();
            assert_eq!(control.center().y, button.center().y, "{selector}");
            assert!(control.right() <= button.left());
        }
        let mode = vcx.debug_bounds("composer-mode").unwrap();
        vcx.simulate_click(mode.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        let menu = vcx.debug_bounds("mode-menu").unwrap();
        assert!(
            (mode.top() - menu.bottom() - px(6.)).abs() <= px(1.),
            "{menu:?} {mode:?}"
        );
        assert!((mode.left() - menu.left()).abs() <= px(1.));
        assert!(menu.size.height <= px(250.), "{menu:?}");

        // Model and effort upward menus anchor cleanly above their triggers and toggle closed on
        // second click.
        let model_btn = vcx.debug_bounds("composer-model").unwrap();
        vcx.simulate_click(model_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        let model_menu = vcx.debug_bounds("model-menu").unwrap();
        assert!(
            model_menu.bottom() <= model_btn.top(),
            "{model_menu:?} {model_btn:?}"
        );
        vcx.simulate_click(model_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!shell.read_with(vcx, |s, cx| s.composer.read(cx).is_model_menu_open()));

        vcx.simulate_click(model_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        let effort_btn = vcx.debug_bounds("composer-effort").unwrap();
        vcx.simulate_click(effort_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!shell.read_with(vcx, |s, cx| s.composer.read(cx).is_model_menu_open()));
        let effort_menu = vcx.debug_bounds("effort-menu").unwrap();
        assert!(
            effort_menu.bottom() <= effort_btn.top(),
            "{effort_menu:?} {effort_btn:?}"
        );
        vcx.simulate_click(effort_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!shell.read_with(vcx, |s, cx| s.composer.read(cx).is_effort_menu_open()));

        vcx.simulate_click(effort_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(shell.read_with(vcx, |s, cx| s.composer.read(cx).is_effort_menu_open()));

        vcx.simulate_click(button.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!shell.read_with(vcx, |s, cx| s.composer.read(cx).is_policy_menu_open()));
        assert!(!shell.read_with(vcx, |s, cx| s.composer.read(cx).is_effort_menu_open()));
        let popup = vcx.debug_bounds("context-popover").unwrap();
        assert!(popup.bottom() <= button.top(), "{popup:?} {button:?}");
        vcx.simulate_click(button.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!shell.read_with(vcx, |s, cx| s.composer.read(cx).context_open));
        shell.update(vcx, |s, cx| {
            s.active_session(cx).unwrap().update(cx, |vm, cx| {
                for i in 0..45 {
                    vm.model
                        .push_user_message(format!("Turn {i}"), Vec::new(), i);
                }
                cx.notify();
            });
        });
        vcx.run_until_parked();
        let rail = vcx.debug_bounds("turn-rail").unwrap();
        assert!(rail.left() > button.right(), "{rail:?} {button:?}");
        vcx.simulate_mouse_move(rail.center(), None, gpui::Modifiers::default());
        vcx.run_until_parked();
        let preview = vcx.debug_bounds("turn-preview").unwrap();
        assert!(preview.right() <= rail.left(), "{preview:?} {rail:?}");
        vcx.simulate_mouse_move(button.center(), None, gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(shell.read_with(vcx, |s, cx| s.chat.read(cx).preview.is_none()));
        let edit = vcx.debug_bounds("chat-edit-44").unwrap();
        vcx.simulate_mouse_move(edit.center(), None, gpui::Modifiers::default());
        vcx.simulate_click(edit.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert_eq!(s.composer.read(cx).editor().read(cx).text(), "Turn 44");
            assert_eq!(s.active_session(cx).unwrap().read(cx).model.items.len(), 45);
        });
        shell.update(vcx, |s, cx| {
            s.open_settings_section(SettingsSection::Models, cx);
        });
        vcx.run_until_parked();
        let body = vcx.debug_bounds("settings-body").unwrap();
        let before = vcx.debug_bounds("settings-content").unwrap();
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: body.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-190.))),
            ..Default::default()
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("settings-content").unwrap().top() < before.top());
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: body.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(400.))),
            ..Default::default()
        });
        vcx.run_until_parked();
        assert!(shell.read_with(vcx, |s, cx| s.chat.read(cx).is_pinned_to_bottom()));
        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[gpui::test]
    fn open_modal_suppresses_global_shortcuts_and_actions(cx: &mut TestAppContext) {
        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            _ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = fixture;

        wait_until(vcx, "configured session opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx).is_some_and(|vm| {
                    let model = &vm.read(cx).model;
                    model.session_id.is_some() && model.provider_ready
                })
            })
        });

        let initial_sid = shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .and_then(|vm| vm.read(cx).model.session_id)
        });

        shell.update(vcx, |s, cx| {
            s.open_settings_section(SettingsSection::Models, cx);
        });
        vcx.run_until_parked();

        for keys in ["cmd-n", "cmd-p", "shift-tab"] {
            vcx.simulate_keystrokes(keys);
            vcx.run_until_parked();
        }
        vcx.dispatch_action(actions::NewChat);
        vcx.dispatch_action(actions::OpenModelPicker);
        vcx.dispatch_action(actions::CyclePolicyMode);
        vcx.run_until_parked();

        shell.read_with(vcx, |s, cx| {
            let state = s.app_state().read(cx);
            assert_eq!(state.active_modal, Some(ActiveModal::Settings));
            assert_eq!(state.settings_section, SettingsSection::Models);
            assert_eq!(
                s.active_session(cx)
                    .and_then(|vm| vm.read(cx).model.session_id),
                initial_sid
            );
            assert!(
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.policy_mode == PolicyMode::Standard)
            );
        });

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

        vcx.simulate_keystrokes("shift-tab");
        wait_until(vcx, "Shift+Tab cycles policy mode to AutoEdit", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.policy_mode == PolicyMode::AutoEdit)
            })
        });

        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[gpui::test]
    #[allow(clippy::too_many_lines)]
    fn context_composing_editor_suppresses_global_shortcuts(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler as _;

        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            _ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = fixture;

        wait_until(vcx, "configured session opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx).is_some_and(|vm| {
                    let model = &vm.read(cx).model;
                    model.session_id.is_some() && model.provider_ready
                })
            })
        });

        let initial_sid = shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .and_then(|vm| vm.read(cx).model.session_id)
        });
        let initial_sidebar_open =
            shell.read_with(vcx, |s, cx| s.app_state().read(cx).sidebar_open);
        let initial_inspector_open =
            shell.read_with(vcx, |s, cx| s.app_state().read(cx).inspector_open);

        let compact_editor =
            shell.read_with(vcx, |s, cx| s.composer.read(cx).compact_editor().clone());

        vcx.update(|window, cx| {
            compact_editor.update(cx, |ed, cx| {
                ed.replace_and_mark_text_in_range(None, "nihao", None, window, cx);
            });
        });
        vcx.run_until_parked();

        shell.read_with(vcx, |s, cx| {
            assert!(s.is_any_editor_composing(cx));
            assert!(!s.can_run_global_shortcut(cx));
        });

        for keys in ["cmd-n", "cmd-p", "cmd-b", "cmd-i", "shift-tab"] {
            vcx.simulate_keystrokes(keys);
            vcx.run_until_parked();
        }
        vcx.dispatch_action(actions::NewChat);
        vcx.dispatch_action(actions::OpenModelPicker);
        vcx.dispatch_action(actions::ToggleSidebar);
        vcx.dispatch_action(actions::ToggleInspector);
        vcx.dispatch_action(actions::CyclePolicyMode);
        vcx.run_until_parked();

        shell.read_with(vcx, |s, cx| {
            let state = s.app_state().read(cx);
            assert_eq!(state.active_modal, None);
            assert_eq!(state.sidebar_open, initial_sidebar_open);
            assert_eq!(state.inspector_open, initial_inspector_open);
            assert_eq!(
                s.active_session(cx)
                    .and_then(|vm| vm.read(cx).model.session_id),
                initial_sid
            );
            assert!(
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.policy_mode == PolicyMode::Standard)
            );
        });

        vcx.update(|window, cx| {
            compact_editor.update(cx, |ed, cx| ed.unmark_text(window, cx));
        });
        vcx.run_until_parked();

        // Branch popover search/create editor IME composition must also suppress global shortcuts.
        let branch_editor =
            shell.read_with(vcx, |s, cx| s.composer.read(cx).branch_editor().clone());
        vcx.update(|window, cx| {
            branch_editor.update(cx, |ed, cx| {
                ed.replace_and_mark_text_in_range(None, "fenzhi", None, window, cx);
            });
        });
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert!(s.is_any_editor_composing(cx));
            assert!(!s.can_run_global_shortcut(cx));
        });
        vcx.update(|window, cx| {
            branch_editor.update(cx, |ed, cx| ed.unmark_text(window, cx));
        });
        vcx.run_until_parked();

        shell.read_with(vcx, |s, cx| {
            assert!(!s.is_any_editor_composing(cx));
            assert!(s.can_run_global_shortcut(cx));
        });

        vcx.simulate_keystrokes("shift-tab");
        wait_until(
            vcx,
            "Shift+Tab works again after IME composition ends",
            |vcx| {
                shell.read_with(vcx, |s, cx| {
                    s.active_session(cx)
                        .is_some_and(|vm| vm.read(cx).model.policy_mode == PolicyMode::AutoEdit)
                })
            },
        );

        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[gpui::test]
    fn notifications_toggle_persists_desktop_preferences_to_disk(cx: &mut TestAppContext) {
        use crate::runtime::persistence::load_preferences;

        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            _ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = fixture;

        let prefs_dir = tempdir();
        assert!(prefs_dir.is_ok(), "failed to create preferences tempdir");
        let Some(prefs_dir) = prefs_dir.ok() else {
            return;
        };
        let prefs_path = prefs_dir.path().join("desktop.json");

        shell.update(vcx, |s, _cx| {
            s.preferences_path = Some(prefs_path.clone());
        });

        wait_until(vcx, "configured session opened", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.session_id.is_some())
            })
        });

        shell.update(vcx, |s, cx| {
            s.open_settings_section(SettingsSection::Appearance, cx);
            s.app_state().update(cx, |state, cx| {
                state.set_notifications_enabled(false, cx);
            });
        });

        wait_until(vcx, "notifications_enabled=false persisted to disk", |_| {
            load_preferences(&prefs_path).is_ok_and(|prefs| !prefs.notifications_enabled)
        });

        shell.update(vcx, |s, cx| {
            s.app_state().update(cx, |state, cx| {
                state.set_notifications_enabled(true, cx);
            });
            s.app_state().update(cx, AppState::close_modal);
        });

        wait_until(vcx, "notifications_enabled=true persisted to disk", |_| {
            load_preferences(&prefs_path).is_ok_and(|prefs| prefs.notifications_enabled)
        });

        // Verify sidebar workspace collapse toggles persist cleanly to disk via AppState observer.
        let collapsed_ws = PathBuf::from("/work/collapsed-project");
        shell.update(vcx, |s, cx| {
            s.app_state().update(cx, |state, cx| {
                let _ = state.toggle_workspace_collapsed(&collapsed_ws, cx);
            });
        });

        let collapsed_for_check = collapsed_ws.clone();
        wait_until(vcx, "collapsed_workspaces persisted to disk", |_| {
            load_preferences(&prefs_path)
                .is_ok_and(|prefs| prefs.collapsed_workspaces == vec![collapsed_for_check.clone()])
        });

        shell.update(vcx, |s, cx| {
            s.app_state().update(cx, |state, cx| {
                let _ = state.toggle_workspace_collapsed(&collapsed_ws, cx);
            });
        });

        wait_until(
            vcx,
            "expanded collapsed_workspaces persisted to disk",
            |_| {
                load_preferences(&prefs_path)
                    .is_ok_and(|prefs| prefs.collapsed_workspaces.is_empty())
            },
        );

        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[test]
    fn clamp_sidebar_and_inspector_resize_widths_respect_chat_min_width() {
        let assert_close = |actual: f32, expected: f32| {
            assert!(
                (actual - expected).abs() < f32::EPSILON,
                "expected {expected}, got {actual}"
            );
        };

        // At minimum 900px viewport with both panels open, neither panel may exceed min bounds.
        assert_close(
            clamp_sidebar_resize_width(350.0, metrics::WINDOW_MIN_WIDTH, true, 320.0),
            metrics::SIDEBAR_MIN_WIDTH,
        );
        assert_close(
            clamp_inspector_resize_width(600.0, metrics::WINDOW_MIN_WIDTH, true, 200.0),
            metrics::INSPECTOR_MIN_WIDTH,
        );

        // At 1100px with sidebar 248px open, inspector max = 1100 - 252 - 372 - 4 = 472px.
        assert_close(
            clamp_inspector_resize_width(680.0, 1100.0, true, 248.0),
            472.0,
        );
        // At 1100px with inspector 420px open, sidebar max = 1100 - 424 - 372 - 4 = 300px.
        assert_close(
            clamp_sidebar_resize_width(380.0, 1100.0, true, 420.0),
            300.0,
        );

        // When sidebar is closed on 900px viewport, inspector can grow up to 900 - 372 - 4 = 524px.
        assert_close(
            clamp_inspector_resize_width(600.0, metrics::WINDOW_MIN_WIDTH, false, 248.0),
            524.0,
        );

        // Non-finite inputs fall back cleanly to defaults within bounds.
        assert_close(
            clamp_sidebar_resize_width(f32::NAN, 1320.0, false, 420.0),
            metrics::SIDEBAR_DEFAULT_WIDTH,
        );
        assert_close(
            clamp_inspector_resize_width(f32::INFINITY, 1320.0, true, 248.0),
            metrics::INSPECTOR_DEFAULT_WIDTH,
        );
    }

    #[gpui::test]
    fn unbound_escape_keeps_shell_focus_and_expanded_inspector_syncs_titlebar(
        cx: &mut TestAppContext,
    ) {
        // Part 1: Unbound project-picker window must never focus unmounted composer on Escape.
        let (unbound_shell, vcx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            MainShell::new_internal(
                DesktopPreferences::default(),
                None,
                None,
                Rc::new(|_, _, _| panic!("unexpected session")),
                None,
                None,
                window,
                cx,
            )
        });
        vcx.run_until_parked();

        unbound_shell.update(vcx, |s, cx| {
            s.open_settings_section(SettingsSection::Appearance, cx);
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        let composer_editor = unbound_shell.read_with(vcx, |s, cx| {
            assert!(s.app_state.read(cx).active_modal.is_none());
            s.composer.read(cx).editor().clone()
        });
        assert!(
            !vcx.update(|window, cx| composer_editor.read(cx).is_focused(window)),
            "Escape on unbound window must not focus the unmounted composer editor"
        );

        // Part 2: Inspector expand / collapse / close keeps MainShell and Titlebar in sync.
        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            _ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = fixture;

        shell.update(vcx, |s, cx| {
            s.app_state.update(cx, |state, cx| {
                state.set_inspector_open(true, cx);
            });
            s.inspector.update(cx, |_insp, cx| {
                cx.emit(InspectorEvent::Expand(true));
            });
        });
        vcx.run_until_parked();
        shell.read_with(vcx, |s, _cx| {
            assert!(s.inspector_expanded);
        });

        shell.update(vcx, |s, cx| {
            s.inspector.update(cx, |_insp, cx| {
                cx.emit(InspectorEvent::Close);
            });
        });
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert!(!s.inspector_expanded);
            assert!(!s.app_state.read(cx).inspector_open);
        });

        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[gpui::test]
    fn handle_bridge_events_batch_coalesces_stream_and_refreshes_workspace_index(
        cx: &mut TestAppContext,
    ) {
        use medal_protocol::{TokenUsage, ToolCallId, TurnId};

        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            _ws: ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = fixture;

        wait_until(vcx, "initial session and workspace index ready", |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|vm| vm.read(cx).model.session_id.is_some())
                    && s.runtime
                        .as_ref()
                        .and_then(|r| r.workspace_index.as_ref())
                        .is_some_and(WorkspaceIndexHandle::is_ready)
            })
        });

        // Create a brand-new file on disk after the initial scan finished.
        let new_file = ws.path().join("agent_created_module.rs");
        std::fs::write(&new_file, "pub fn created() {}\n").expect("write new file");

        let tab_id = shell.read_with(vcx, |s, _| {
            s.runtime.as_ref().expect("runtime").session_tab_id
        });
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("call_write_1").expect("valid tool call id");

        shell.update(vcx, |s, cx| {
            let mut batch = vec![
                BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }),
                BridgeEvent::StreamBatch {
                    turn_id,
                    text_delta: "Writing ".to_owned(),
                    thinking_delta: String::new(),
                },
                BridgeEvent::StreamBatch {
                    turn_id,
                    text_delta: "agent_created_module.rs".to_owned(),
                    thinking_delta: String::new(),
                },
                BridgeEvent::Agent(AgentEvent::ToolFinished {
                    turn_id,
                    call_id,
                    tool_name: "write_file".to_owned(),
                    is_error: false,
                    output_preview: "ok".to_owned(),
                    output: Some("ok".to_owned()),
                    spill_path: None,
                    original_output_bytes: Some(2),
                }),
                BridgeEvent::Agent(AgentEvent::TurnCompleted {
                    turn_id,
                    usage: TokenUsage::default(),
                    stop_reason: StopReason::EndTurn,
                }),
            ];
            let keep_running = s.handle_bridge_events_batch(tab_id, &mut batch, cx);
            assert!(keep_running);
            assert!(batch.is_empty());
        });

        shell.read_with(vcx, |s, cx| {
            let session = s.active_session(cx).expect("active session");
            assert!(session.read(cx).model.items.iter().any(|item| {
                matches!(
                    item,
                    DesktopTranscriptItem::AssistantText { markdown, .. }
                        if markdown == "Writing agent_created_module.rs"
                )
            }));
        });

        // Verify `effects.refresh_workspace_index` triggered a re-scan that finds the new file.
        wait_until(
            vcx,
            "workspace index refreshed with agent_created_module.rs",
            |vcx| {
                shell.read_with(vcx, |s, _| {
                    s.runtime
                        .as_ref()
                        .and_then(|r| r.workspace_index.as_ref())
                        .is_some_and(|idx| {
                            idx.search("agent_created_module", 10)
                                .iter()
                                .any(|m| m.relative_path == "agent_created_module.rs")
                        })
                })
            },
        );

        drain_shell_bridges(&rt, &shell, vcx);
    }

    #[gpui::test]
    fn inspector_drawer_visibility_tracks_initial_state_toggles_and_close(cx: &mut TestAppContext) {
        let Some(fixture) = setup_test_shell(cx) else {
            return;
        };
        let TestShellFixture {
            _ws,
            _session_dir,
            rt,
            shell,
            vcx,
            ..
        } = fixture;

        let initial_open = shell.read_with(vcx, |s, cx| {
            let state = s.app_state.read(cx);
            let expected = state.inspector_open && state.active_tab.is_some();
            assert_eq!(s.inspector.read(cx).is_drawer_visible(), expected);
            expected
        });

        shell.update_in(vcx, |s, window, cx| {
            s.toggle_inspector(window, cx);
        });
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert_eq!(s.inspector.read(cx).is_drawer_visible(), !initial_open);
        });

        shell.update_in(vcx, |s, window, cx| {
            s.open_inspector_tab(InspectorTab::Terminal, window, cx);
        });
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert!(s.inspector.read(cx).is_drawer_visible());
        });

        shell.update(vcx, |s, cx| {
            s.inspector.update(cx, |_insp, cx| {
                cx.emit(InspectorEvent::Close);
            });
        });
        vcx.run_until_parked();
        shell.read_with(vcx, |s, cx| {
            assert!(!s.inspector.read(cx).is_drawer_visible());
        });

        drain_shell_bridges(&rt, &shell, vcx);
    }
}
