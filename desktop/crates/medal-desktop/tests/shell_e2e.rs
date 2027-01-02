//! Offline end-to-end `#[gpui::test]` integration suite for [`MainShell`] v2 single-session
//! windows, non-blocking onboarding, section-routed Settings, YOLO confirmation, and clean window
//! shutdown releasing session write locks.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream;
use gpui::{AppContext as _, TestAppContext, VisualTestContext, WindowHandle, WindowOptions};
use medal_app::auth::AuthStore;
use medal_bootstrap::LaunchOptions;
use medal_bootstrap::client::Launch;
use medal_bootstrap::config::resolve_config;
use medal_core::{
    BoxStream, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ProviderError,
    SessionStore as _,
};
use medal_desktop::runtime::TokioRuntime;
use medal_desktop::runtime::bridge::{SessionBridgeHandle, spawn_session_bridge_with_launch};
use medal_desktop::runtime::protocol::UiCommand;
use medal_desktop::runtime::session_store::DesktopSessionStore;
use medal_desktop::state::types::{
    ActiveModal, ConfirmAction, DesktopPreferences, DesktopTranscriptItem, SettingsSection,
    SidebarTab, ThemePreference,
};
use medal_desktop::state::{AppState, WindowRegistry};
use medal_desktop::theme::MedalTheme;
use medal_desktop::ui::chat::ChatViewEvent;
use medal_desktop::ui::inspector::{InspectorEvent, InspectorPaneKind};
use medal_desktop::ui::modals::ModalEvent;
use medal_desktop::ui::shell::MainShell;
use medal_desktop::ui::shell::actions::ToggleFileManager;
use medal_desktop::ui::sidebar::SidebarEvent;
use medal_protocol::{
    ContentBlock, EntryPayload, PolicyMode, SessionEntry, SessionId, StopReason, TokenUsage,
};
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;
use tempfile::tempdir;
use tokio::sync::Mutex;

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

struct OfflineProvider {
    batches: Mutex<VecDeque<Vec<Result<ModelStreamEvent, ProviderError>>>>,
}

impl OfflineProvider {
    fn with_batches(batches: Vec<Vec<Result<ModelStreamEvent, ProviderError>>>) -> Self {
        Self {
            batches: Mutex::new(batches.into()),
        }
    }
}

#[async_trait]
impl ModelProvider for OfflineProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::claude_5_6()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        let events = self.batches.lock().await.pop_front().unwrap_or_else(|| {
            vec![
                Ok(ModelStreamEvent::TextDelta("ok".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]
        });
        Ok(Box::pin(stream::iter(events)))
    }
}

fn build_offline_launch(
    ws: &Path,
    session_dir: &Path,
    provider: Option<Arc<dyn ModelProvider>>,
) -> Launch {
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
    .expect("resolve offline config");
    let mut launch = Launch::new(resolved);
    launch.provider = provider;
    launch.allow_unconfigured = true;
    launch.options.interactive = true;
    launch.options.auto_title = false;
    launch.options.catalog = Some(ModelCatalog::builtin());
    launch.options.auth_store = Some(AuthStore::default());
    launch
}

fn wait_until<F>(cx: &mut VisualTestContext, timeout: Duration, label: &str, mut predicate: F)
where
    F: FnMut(&mut VisualTestContext) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        cx.run_until_parked();
        if predicate(cx) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for: {label}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Shut down the shell's session and wait until every bridge has fully closed.
///
/// `#[gpui::test]` forbids parking before running `on_app_quit` hooks, so a bridge still draining
/// on the real Tokio runtime at test end would panic with "parked with nothing left to run".
fn shutdown_and_drain_bridges(shell: &gpui::Entity<MainShell>, cx: &mut VisualTestContext) {
    cx.background_executor.allow_parking();
    shell.update(cx, |s, _cx| s.shutdown_session());
    wait_until(cx, WAIT_TIMEOUT, "all session bridges closed", |cx| {
        shell.update(cx, |s, _cx| !s.has_live_bridges())
    });
}

#[gpui::test]
fn unconfigured_cold_launch_is_non_blocking_and_routes_to_models_settings(cx: &mut TestAppContext) {
    let ws = tempdir().expect("workspace tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    cx.update(|cx| {
        let _ = TokioRuntime::init_global(cx).expect("init TokioRuntime");
    });

    let (shell, vcx) = cx.add_window_view(|window, cx| {
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let launch = build_offline_launch(&ws_root, &session_dir_path, None);
                spawn_session_bridge_with_launch(rt, launch, resume)
            },
            window,
            cx,
        )
    });

    wait_until(
        vcx,
        WAIT_TIMEOUT,
        "SessionOpened on unconfigured cold launch",
        |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|session| session.read(cx).model.session_id.is_some())
            })
        },
    );

    shell.read_with(vcx, |s, cx| {
        let session = s.active_session(cx).expect("active session");
        assert!(
            !session.read(cx).model.provider_ready,
            "unconfigured launch must report provider_ready == false"
        );
        assert!(
            s.app_state().read(cx).active_modal.is_none(),
            "unconfigured cold launch must NOT pop up a blocking modal"
        );
        assert!(
            !s.app_state().read(cx).inspector_open,
            "right inspector must default to closed on cold start"
        );
    });

    // Clicking the inline welcome setup strip opens Settings directly to Models & Providers.
    shell.update(vcx, |s, cx| {
        s.chat().update(cx, |_chat, cx| {
            cx.emit(ChatViewEvent::OpenModelsSettings);
        });
    });
    vcx.run_until_parked();

    shell.read_with(vcx, |s, cx| {
        let state = s.app_state().read(cx);
        assert_eq!(state.active_modal, Some(ActiveModal::Settings));
        assert_eq!(state.settings_section, SettingsSection::Models);
        assert!(
            s.modal_host().read(cx).can_dismiss(cx),
            "Settings modal opened from inline setup strip must remain dismissible"
        );
    });

    // Sidebar footer can also open Settings to a specific section cleanly.
    shell.update(vcx, |s, cx| {
        s.sidebar().update(cx, |_sidebar, cx| {
            cx.emit(SidebarEvent::OpenSettings(SettingsSection::Approver));
        });
    });
    vcx.run_until_parked();

    shell.read_with(vcx, |s, cx| {
        let state = s.app_state().read(cx);
        assert_eq!(state.active_modal, Some(ActiveModal::Settings));
        assert_eq!(state.settings_section, SettingsSection::Approver);
    });

    shutdown_and_drain_bridges(&shell, vcx);
}

#[gpui::test]
fn configured_offline_provider_streams_and_populates_transcript(cx: &mut TestAppContext) {
    let ws = tempdir().expect("workspace tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    let provider: Arc<dyn ModelProvider> = Arc::new(OfflineProvider::with_batches(vec![vec![
        Ok(ModelStreamEvent::ThinkingDelta("plan ".to_owned())),
        Ok(ModelStreamEvent::ThinkingDelta("carefully".to_owned())),
        Ok(ModelStreamEvent::TextDelta("Hello ".to_owned())),
        Ok(ModelStreamEvent::TextDelta("from ".to_owned())),
        Ok(ModelStreamEvent::TextDelta("Medal Desktop!".to_owned())),
        Ok(ModelStreamEvent::Usage(TokenUsage {
            input_tokens: 42,
            output_tokens: 18,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })),
        Ok(ModelStreamEvent::Done {
            stop_reason: StopReason::EndTurn,
        }),
    ]]));

    cx.update(|cx| {
        let _ = TokioRuntime::init_global(cx).expect("init TokioRuntime");
    });

    let provider_for_factory = Arc::clone(&provider);
    let (shell, vcx) = cx.add_window_view(|window, cx| {
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let launch = build_offline_launch(
                    &ws_root,
                    &session_dir_path,
                    Some(Arc::clone(&provider_for_factory)),
                );
                spawn_session_bridge_with_launch(rt, launch, resume)
            },
            window,
            cx,
        )
    });

    wait_until(vcx, WAIT_TIMEOUT, "configured SessionOpened", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx).is_some_and(|session| {
                let model = &session.read(cx).model;
                model.session_id.is_some() && model.provider_ready
            })
        })
    });

    shell.read_with(vcx, |s, cx| {
        assert!(
            s.app_state().read(cx).active_modal.is_none(),
            "configured cold launch should not open any modal"
        );
    });

    shell.update(vcx, |s, cx| {
        s.send_prompt("Say hello".to_owned(), Vec::new(), cx);
    });

    wait_until(vcx, WAIT_TIMEOUT, "TurnCompleted in transcript", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx).is_some_and(|session| {
                let model = &session.read(cx).model;
                !model.is_busy
                    && model.items.iter().any(|item| {
                        matches!(
                            item,
                            DesktopTranscriptItem::TurnFooter {
                                stop_reason: StopReason::EndTurn,
                                ..
                            }
                        )
                    })
            })
        })
    });

    shell.read_with(vcx, |s, cx| {
        let session = s.active_session(cx).expect("active session");
        let items = &session.read(cx).model.items;

        assert!(items.iter().any(|item| {
            matches!(item, DesktopTranscriptItem::UserMessage { text, .. } if text == "Say hello")
        }));
        assert!(items.iter().any(|item| {
            matches!(
                item,
                DesktopTranscriptItem::AssistantThinking { text, .. } if text == "plan carefully"
            )
        }));
        assert!(items.iter().any(|item| {
            matches!(
                item,
                DesktopTranscriptItem::AssistantText { markdown, .. }
                    if markdown == "Hello from Medal Desktop!"
            )
        }));
        assert!(
            s.chat().read(cx).row_count() >= 4,
            "ChatView virtual list must reflect committed transcript items"
        );
    });

    shutdown_and_drain_bridges(&shell, vcx);
}

#[gpui::test]
#[allow(clippy::too_many_lines)]
fn single_session_window_registry_workspace_switch_and_shutdown_release_write_locks(
    cx: &mut TestAppContext,
) {
    let ws_a = tempdir().expect("ws_a tempdir");
    let ws_b = tempdir().expect("ws_b tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    let captured_bridges: Arc<StdMutex<Vec<(PathBuf, SessionBridgeHandle)>>> =
        Arc::new(StdMutex::new(Vec::new()));
    let bridges_for_factory = Arc::clone(&captured_bridges);

    let rt = cx.update(|cx| TokioRuntime::init_global(cx).expect("init TokioRuntime"));

    let (shell, vcx) = cx.add_window_view(|window, cx| {
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws_a.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let provider: Arc<dyn ModelProvider> =
                    Arc::new(OfflineProvider::with_batches(vec![vec![
                        Ok(ModelStreamEvent::TextDelta("window reply".to_owned())),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                        }),
                    ]]));
                let launch = build_offline_launch(&ws_root, &session_dir_path, Some(provider));
                let handle = spawn_session_bridge_with_launch(rt, launch, resume);
                bridges_for_factory
                    .lock()
                    .expect("lock bridges")
                    .push((ws_root, handle.clone()));
                handle
            },
            window,
            cx,
        )
    });

    wait_until(vcx, WAIT_TIMEOUT, "workspace A SessionOpened", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.session_id.is_some())
        })
    });

    let (window_id, session_a, first_session_id) = shell.read_with(vcx, |s, cx| {
        let session = s.active_session(cx).expect("session A");
        let sid = session.read(cx).model.session_id.expect("session A id");
        assert_eq!(
            s.app_state().read(cx).tabs.len(),
            1,
            "single-session window must hold exactly one active session"
        );
        let reg = cx.global::<WindowRegistry>();
        assert_eq!(reg.find_window_by_session(sid), Some(s.window_id()));
        (s.window_id(), session, sid)
    });

    // Complete a turn on workspace A so its JSONL file & write lock are acquired on disk.
    shell.update(vcx, |s, cx| {
        s.send_prompt("hello workspace A".to_owned(), Vec::new(), cx);
    });
    wait_until(vcx, WAIT_TIMEOUT, "workspace A TurnCompleted", |vcx| {
        session_a.read_with(vcx, |vm, _cx| {
            !vm.model.is_busy
                && vm
                    .model
                    .items
                    .iter()
                    .any(|item| matches!(item, DesktopTranscriptItem::TurnFooter { .. }))
        })
    });

    // Switch this window to workspace B -> workspace A's bridge shuts down and releases its lock!
    shell.update_in(vcx, |s, window, cx| {
        s.switch_workspace(ws_b.path().to_path_buf(), None, window, cx);
    });

    wait_until(vcx, WAIT_TIMEOUT, "workspace B SessionOpened", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx).is_some_and(|session| {
                let sid = session.read(cx).model.session_id;
                sid.is_some() && sid != Some(first_session_id)
            })
        })
    });

    let second_session_id = shell.read_with(vcx, |s, cx| {
        let session = s.active_session(cx).expect("session B");
        let sid = session.read(cx).model.session_id.expect("session B id");
        assert_eq!(s.app_state().read(cx).tabs.len(), 1);
        assert_eq!(s.chat().read(cx).session(), &session);
        let reg = cx.global::<WindowRegistry>();
        assert_eq!(reg.find_window_by_session(first_session_id), None);
        assert_eq!(reg.find_window_by_session(sid), Some(window_id));
        sid
    });

    let bridge_a = captured_bridges
        .lock()
        .expect("lock bridges")
        .first()
        .expect("bridge A")
        .1
        .clone();
    wait_until(vcx, WAIT_TIMEOUT, "bridge A closed", |_vcx| {
        bridge_a.is_closed()
    });

    // Verify workspace A's session write lock on disk has been cleanly released.
    let session_dir_verify_a = session_dir.path().to_path_buf();
    rt.handle().block_on(async move {
        let store = JsonlSessionStore::new(&session_dir_verify_a);
        let lock = store
            .acquire_write_lock(&first_session_id)
            .await
            .expect("replaced workspace's session write lock must be released");
        drop(lock);
    });

    // Run a turn on workspace B so its lock is held, then close window cleanly via Cmd+W path.
    shell.update(vcx, |s, cx| {
        s.send_prompt("hello workspace B".to_owned(), Vec::new(), cx);
    });
    wait_until(vcx, WAIT_TIMEOUT, "workspace B TurnCompleted", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx).is_some_and(|session| {
                let model = &session.read(cx).model;
                !model.is_busy
                    && model
                        .items
                        .iter()
                        .any(|item| matches!(item, DesktopTranscriptItem::TurnFooter { .. }))
            })
        })
    });

    shell.update_in(vcx, |s, window, cx| {
        s.close_current_window(window, cx);
    });

    let bridge_b = captured_bridges
        .lock()
        .expect("lock bridges")
        .get(1)
        .expect("bridge B")
        .1
        .clone();
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        cx.run_until_parked();
        if bridge_b.is_closed() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for bridge B closed on window close"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Verify WindowRegistry unregistered the closed window and session B's write lock is free.
    cx.update(|cx| {
        let reg = cx.global::<WindowRegistry>();
        assert_eq!(reg.find_window_by_session(second_session_id), None);
    });
    let session_dir_verify_b = session_dir.path().to_path_buf();
    rt.handle().block_on(async move {
        let store = JsonlSessionStore::new(&session_dir_verify_b);
        let lock = store
            .acquire_write_lock(&second_session_id)
            .await
            .expect("closed window's session write lock must be released");
        drop(lock);
    });
}

fn open_test_shell_window(
    ws: PathBuf,
    session_dir: PathBuf,
    cx: &mut TestAppContext,
) -> WindowHandle<MainShell> {
    cx.update(|cx| {
        cx.open_window(WindowOptions::default(), move |window, cx| {
            cx.new(|cx| {
                MainShell::new_with_bridge_factory(
                    DesktopPreferences::default(),
                    ws,
                    move |rt, ws_root, resume| {
                        let provider: Arc<dyn ModelProvider> =
                            Arc::new(OfflineProvider::with_batches(Vec::new()));
                        let launch = build_offline_launch(&ws_root, &session_dir, Some(provider));
                        spawn_session_bridge_with_launch(rt, launch, resume)
                    },
                    window,
                    cx,
                )
            })
        })
    })
    .expect("open test shell window")
}

#[gpui::test]
fn multi_window_registry_focuses_owner_and_syncs_theme_globally(cx: &mut TestAppContext) {
    let ws = tempdir().expect("workspace tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    cx.update(|cx| {
        let _ = TokioRuntime::init_global(cx).expect("init TokioRuntime");
    });

    let win_1 = open_test_shell_window(ws.path().to_path_buf(), session_dir_path.clone(), cx);
    let win_2 = open_test_shell_window(ws.path().to_path_buf(), session_dir_path, cx);

    let deadline = Instant::now() + WAIT_TIMEOUT;
    let (sid_1, sid_2) = loop {
        cx.run_until_parked();
        let s1 = win_1
            .read_with(cx, |shell, cx| {
                shell
                    .active_session(cx)
                    .and_then(|s| s.read(cx).model.session_id)
            })
            .expect("read win_1");
        let s2 = win_2
            .read_with(cx, |shell, cx| {
                shell
                    .active_session(cx)
                    .and_then(|s| s.read(cx).model.session_id)
            })
            .expect("read win_2");
        if let (Some(id1), Some(id2)) = (s1, s2) {
            break (id1, id2);
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for both windows to open sessions"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_ne!(sid_1, sid_2);

    // Clicking session 1 from Window 2's sidebar activates Window 1 instead of colliding with
    // Window 1's session write lock (`SessionBusy`).
    win_2
        .update(cx, |shell, _window, cx| {
            shell.sidebar().update(cx, |_sidebar, cx| {
                cx.emit(SidebarEvent::OpenSession {
                    id: sid_1,
                    workspace: Some(ws.path().to_path_buf()),
                });
            });
        })
        .expect("emit OpenSession on win_2");
    cx.run_until_parked();

    let sid_2_after = win_2
        .read_with(cx, |shell, cx| {
            shell
                .active_session(cx)
                .and_then(|s| s.read(cx).model.session_id)
        })
        .expect("read win_2 after");
    assert_eq!(
        sid_2_after,
        Some(sid_2),
        "window 2 must keep its own session while focusing window 1"
    );

    // Changing theme preference in Window 1 updates global MedalTheme and refreshes all windows.
    win_1
        .update(cx, |shell, _window, cx| {
            shell.modal_host().update(cx, |_modal, cx| {
                cx.emit(ModalEvent::SetThemePreference(ThemePreference::Light));
            });
        })
        .expect("switch theme on win_1");
    cx.run_until_parked();

    cx.update(|cx| {
        assert!(!cx.global::<MedalTheme>().is_dark);
    });

    cx.background_executor.allow_parking();
    win_1
        .update(cx, |shell, window, cx| {
            shell.close_current_window(window, cx);
        })
        .expect("close win_1");
    cx.run_until_parked();

    // Closing Window 1 must NOT tear down Window 2 or unregister Window 2's session.
    cx.update(|cx| {
        let reg = cx.global::<WindowRegistry>();
        assert_eq!(reg.find_window_by_session(sid_1), None);
        assert_eq!(reg.find_window_by_session(sid_2), Some(win_2.window_id()));
    });
    let win_2_still_live = win_2
        .read_with(cx, |shell, cx| {
            shell.active_session(cx).is_some_and(|s| {
                s.read(cx).model.session_id == Some(sid_2) && !s.read(cx).model.bridge_closed
            })
        })
        .expect("read win_2 after win_1 close");
    assert!(
        win_2_still_live,
        "closing window 1 must leave window 2 active and open"
    );

    win_2
        .update(cx, |shell, window, cx| {
            shell.close_current_window(window, cx);
        })
        .expect("close win_2");
    cx.run_until_parked();
}

#[gpui::test]
fn policy_mode_yolo_opens_confirm_modal_instead_of_bypassing(cx: &mut TestAppContext) {
    let ws = tempdir().expect("workspace tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    cx.update(|cx| {
        let _ = TokioRuntime::init_global(cx).expect("init TokioRuntime");
    });

    let (shell, vcx) = cx.add_window_view(|window, cx| {
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let provider: Arc<dyn ModelProvider> =
                    Arc::new(OfflineProvider::with_batches(Vec::new()));
                let launch = build_offline_launch(&ws_root, &session_dir_path, Some(provider));
                spawn_session_bridge_with_launch(rt, launch, resume)
            },
            window,
            cx,
        )
    });

    wait_until(vcx, WAIT_TIMEOUT, "SessionOpened for policy test", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.session_id.is_some())
        })
    });

    // Exercise real popup positioning and hit testing before verifying the confirmation.
    let trigger = vcx.debug_bounds("composer-mode").expect("mode button");
    vcx.simulate_click(trigger.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    let yolo = vcx.debug_bounds("mode-YOLO").expect("YOLO option");
    vcx.simulate_click(yolo.center(), gpui::Modifiers::default());
    vcx.run_until_parked();

    shell.read_with(vcx, |s, cx| {
        let session = s.active_session(cx).expect("active session");
        assert_eq!(
            session.read(cx).model.policy_mode,
            PolicyMode::Standard,
            "policy mode must remain Standard until Yolo confirmation is accepted"
        );
        assert_eq!(
            s.app_state().read(cx).active_modal,
            Some(ActiveModal::Confirm(ConfirmAction::EnableYoloMode))
        );
    });

    // Dismiss confirmation modal without confirming -> mode still Standard.
    shell.update(vcx, |s, cx| {
        s.app_state().update(cx, AppState::close_modal);
    });
    vcx.run_until_parked();

    // Non-Yolo mode switches directly without confirmation modal.
    shell.update(vcx, |s, cx| {
        s.request_policy_mode(PolicyMode::AutoEdit, cx);
    });
    wait_until(vcx, WAIT_TIMEOUT, "PolicyMode::AutoEdit applied", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.policy_mode == PolicyMode::AutoEdit)
        })
    });
    shell.read_with(vcx, |s, cx| {
        assert!(s.app_state().read(cx).active_modal.is_none());
    });

    // Explicit modal confirmation dispatches SetPolicyMode(Yolo) and applies live.
    shell.update(vcx, |s, cx| {
        s.modal_host().update(cx, |_modal, cx| {
            cx.emit(ModalEvent::SendCommand(UiCommand::SetPolicyMode {
                mode: PolicyMode::Yolo,
            }));
        });
    });
    wait_until(vcx, WAIT_TIMEOUT, "confirmed PolicyMode::Yolo", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.policy_mode == PolicyMode::Yolo)
        })
    });

    shutdown_and_drain_bridges(&shell, vcx);
}

async fn seed_persisted_session(
    store: &JsonlSessionStore,
    workspace: &Path,
    title: &str,
    prompt: &str,
    ts_ms: i64,
) -> SessionId {
    let sid = SessionId::new();
    let root = SessionEntry::new(
        None,
        ts_ms,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: Some("anthropic".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: Some(workspace.display().to_string()),
            thinking: None,
            policy_mode: Some(PolicyMode::Standard),
        },
    );
    let user = SessionEntry::new(
        Some(root.id),
        ts_ms + 10,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text(prompt)],
        },
    );
    let renamed = SessionEntry::new(
        Some(user.id),
        ts_ms + 20,
        EntryPayload::SessionRenamed {
            title: title.to_owned(),
        },
    );
    store.append(&sid, &root).await.expect("append root");
    store.append(&sid, &user).await.expect("append user");
    store.append(&sid, &renamed).await.expect("append rename");
    sid
}

#[gpui::test]
#[allow(clippy::too_many_lines)]
fn cross_project_sidebar_lists_all_workspaces_and_switches_projects_smoothly(
    cx: &mut TestAppContext,
) {
    let ws_a = tempdir().expect("ws_a tempdir");
    let ws_b = tempdir().expect("ws_b tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    let canonical_ws_a =
        std::fs::canonicalize(ws_a.path()).unwrap_or_else(|_| ws_a.path().to_path_buf());
    let canonical_ws_b =
        std::fs::canonicalize(ws_b.path()).unwrap_or_else(|_| ws_b.path().to_path_buf());

    let rt = cx.update(|cx| TokioRuntime::init_global(cx).expect("init TokioRuntime"));

    let (s_a, s_b) = rt.handle().block_on(async {
        let raw_store = JsonlSessionStore::new(&session_dir_path);
        let sa = seed_persisted_session(
            &raw_store,
            ws_a.path(),
            "Alpha architecture plan",
            "Design alpha service",
            1_700_000_001_000,
        )
        .await;
        let sb = seed_persisted_session(
            &raw_store,
            ws_b.path(),
            "Beta migration checklist",
            "Migrate beta schema",
            1_700_000_002_000,
        )
        .await;
        (sa, sb)
    });

    let store_for_shell = DesktopSessionStore::new(&session_dir_path);
    let session_dir_for_factory = session_dir_path.clone();
    let (shell, vcx) = cx.add_window_view(|window, cx| {
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws_a.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let provider: Arc<dyn ModelProvider> =
                    Arc::new(OfflineProvider::with_batches(Vec::new()));
                let launch =
                    build_offline_launch(&ws_root, &session_dir_for_factory, Some(provider));
                spawn_session_bridge_with_launch(rt, launch, resume)
            },
            window,
            cx,
        )
        .with_session_store(store_for_shell)
    });

    // Wait for initial ws_a session to open and cross-project sidebar refresh to list BOTH ws_a
    // and ws_b sessions with canonicalized workspace roots.
    wait_until(
        vcx,
        WAIT_TIMEOUT,
        "sidebar lists sessions from both ws_a and ws_b",
        |vcx| {
            shell.read_with(vcx, |s, cx| {
                let state = s.app_state().read(cx);
                let has_a = state.sessions.iter().any(|item| {
                    item.id == s_a && item.workspace_root == Some(canonical_ws_a.clone())
                });
                let has_b = state.sessions.iter().any(|item| {
                    item.id == s_b && item.workspace_root == Some(canonical_ws_b.clone())
                });
                has_a && has_b
            })
        },
    );

    // Collapse ws_b beforehand to verify opening a session in ws_b auto-expands ws_b.
    shell.update(vcx, |s, cx| {
        s.app_state().update(cx, |state, cx| {
            assert!(state.toggle_workspace_collapsed(&canonical_ws_b, cx));
        });
    });

    // Trigger cross-project OpenSession targeting s_b in ws_b.
    shell.update(vcx, |s, cx| {
        s.sidebar().update(cx, |_sidebar, cx| {
            cx.emit(SidebarEvent::OpenSession {
                id: s_b,
                workspace: Some(ws_b.path().to_path_buf()),
            });
        });
    });

    wait_until(
        vcx,
        WAIT_TIMEOUT,
        "MainShell switched workspace to ws_b and resumed s_b",
        |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx).is_some_and(|session| {
                    let model = &session.read(cx).model;
                    model.session_id == Some(s_b) && model.workspace_root == canonical_ws_b
                })
            })
        },
    );

    shell.read_with(vcx, |s, cx| {
        let state = s.app_state().read(cx);
        assert_eq!(state.workspace_root(), Some(canonical_ws_b.as_path()));
        assert!(
            !state.is_workspace_collapsed(&canonical_ws_b),
            "switching to ws_b must auto-expand its folder group"
        );
        let session = s.active_session(cx).expect("active session");
        assert!(
            session.read(cx).model.items.iter().any(|item| {
                matches!(item, DesktopTranscriptItem::UserMessage { text, .. } if text == "Migrate beta schema")
            }),
            "resumed session s_b must hydrate its persisted transcript"
        );
        let reg = cx.global::<WindowRegistry>();
        assert_eq!(reg.find_window_by_session(s_b), Some(s.window_id()));
    });

    // Trigger NewSessionInWorkspace(ws_a) -> switches back to ws_a with a brand-new session.
    shell.update(vcx, |s, cx| {
        s.sidebar().update(cx, |_sidebar, cx| {
            cx.emit(SidebarEvent::NewSessionInWorkspace(
                ws_a.path().to_path_buf(),
            ));
        });
    });

    wait_until(
        vcx,
        WAIT_TIMEOUT,
        "MainShell switched back to ws_a with a fresh session",
        |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx).is_some_and(|session| {
                    let model = &session.read(cx).model;
                    model.workspace_root == canonical_ws_a
                        && model.session_id.is_some()
                        && model.session_id != Some(s_a)
                        && model.session_id != Some(s_b)
                })
            })
        },
    );

    // Trigger NewSessionInWorkspace for a missing folder -> reports an error notice cleanly.
    let missing_dir = ws_a.path().join("does-not-exist-folder");
    shell.update(vcx, |s, cx| {
        s.sidebar().update(cx, |_sidebar, cx| {
            cx.emit(SidebarEvent::NewSessionInWorkspace(missing_dir));
        });
    });
    vcx.run_until_parked();

    shell.read_with(vcx, |s, cx| {
        assert_eq!(
            s.app_state().read(cx).workspace_root(),
            Some(canonical_ws_a.as_path())
        );
        let session = s.active_session(cx).expect("active session");
        assert!(session.read(cx).model.items.iter().any(|item| {
            matches!(
                item,
                DesktopTranscriptItem::SystemNotice { text, is_error: true, .. }
                    if text.contains("Folder not found:")
            )
        }));
    });

    shutdown_and_drain_bridges(&shell, vcx);
}

#[gpui::test]
#[allow(clippy::too_many_lines)]
fn shortcuts_dedup_new_chat_shift_tab_and_cmd_w_with_open_modal(cx: &mut TestAppContext) {
    let ws = tempdir().expect("workspace tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    let rt = cx.update(|cx| TokioRuntime::init_global(cx).expect("init TokioRuntime"));
    let captured_bridges: Arc<StdMutex<Vec<SessionBridgeHandle>>> =
        Arc::new(StdMutex::new(Vec::new()));
    let bridges_for_factory = Arc::clone(&captured_bridges);

    let (shell, vcx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let provider: Arc<dyn ModelProvider> =
                    Arc::new(OfflineProvider::with_batches(Vec::new()));
                let launch = build_offline_launch(&ws_root, &session_dir_path, Some(provider));
                let handle = spawn_session_bridge_with_launch(rt, launch, resume);
                bridges_for_factory
                    .lock()
                    .expect("lock bridges")
                    .push(handle.clone());
                handle
            },
            window,
            cx,
        )
    });

    wait_until(vcx, WAIT_TIMEOUT, "initial SessionOpened", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.session_id.is_some())
        })
    });

    let first_sid = shell.read_with(vcx, |s, cx| {
        s.active_session(cx)
            .and_then(|session| session.read(cx).model.session_id)
            .expect("first session id")
    });

    // `Shift+Tab` is ignored while a secondary editor (sidebar search) holds focus.
    shell.update_in(vcx, |s, window, cx| {
        s.sidebar().update(cx, |sb, cx| sb.focus_search(window, cx));
    });
    vcx.run_until_parked();
    vcx.simulate_keystrokes("shift-tab");
    vcx.run_until_parked();
    shell.read_with(vcx, |s, cx| {
        assert_eq!(
            s.active_session(cx)
                .expect("session")
                .read(cx)
                .model
                .policy_mode,
            PolicyMode::Standard,
            "Shift+Tab must not cycle policy mode while sidebar search is focused"
        );
    });

    // Returning focus to composer lets the unified `Shift+Tab` keybinding cycle policy mode.
    shell.update_in(vcx, |s, window, cx| {
        s.composer().update(cx, |c, cx| c.focus_editor(window, cx));
    });
    vcx.run_until_parked();
    vcx.simulate_keystrokes("shift-tab");
    wait_until(vcx, WAIT_TIMEOUT, "Shift+Tab cycled to AutoEdit", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.policy_mode == PolicyMode::AutoEdit)
        })
    });

    // `Cmd+N` routes through the deduplicated `actions::NewChat` path and opens a fresh session.
    vcx.simulate_keystrokes("cmd-n");
    wait_until(
        vcx,
        WAIT_TIMEOUT,
        "Cmd+N switched to a fresh session",
        |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx).is_some_and(|session| {
                    let sid = session.read(cx).model.session_id;
                    sid.is_some() && sid != Some(first_sid)
                })
            })
        },
    );
    let second_sid = shell.read_with(vcx, |s, cx| {
        s.active_session(cx)
            .and_then(|session| session.read(cx).model.session_id)
            .expect("second session id")
    });

    // Open Settings modal, then press `Cmd+W`: must still close the window and release lock.
    shell.update(vcx, |s, cx| {
        s.open_settings_section(SettingsSection::Appearance, cx);
    });
    vcx.run_until_parked();
    shell.read_with(vcx, |s, cx| {
        assert_eq!(
            s.app_state().read(cx).active_modal,
            Some(ActiveModal::Settings)
        );
    });

    vcx.simulate_keystrokes("cmd-w");

    let bridge = captured_bridges
        .lock()
        .expect("lock bridges")
        .first()
        .expect("bridge")
        .clone();
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        cx.run_until_parked();
        if bridge.is_closed() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Cmd+W with open modal to close window and shut down bridge"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    cx.update(|cx| {
        let reg = cx.global::<WindowRegistry>();
        assert_eq!(reg.find_window_by_session(second_sid), None);
    });

    let verify_dir = session_dir.path().to_path_buf();
    rt.handle().block_on(async move {
        let store = JsonlSessionStore::new(&verify_dir);
        let lock = store
            .acquire_write_lock(&second_sid)
            .await
            .expect("Cmd+W with open modal must release session write lock");
        drop(lock);
    });
}

#[gpui::test]
fn resize_drag_clamps_bounds_and_clears_stuck_drag_without_button(cx: &mut TestAppContext) {
    use gpui::{Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, point, px, size};
    use medal_desktop::theme::metrics;

    let ws = tempdir().expect("workspace tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    cx.update(|cx| {
        let _ = TokioRuntime::init_global(cx).expect("init TokioRuntime");
    });

    let (shell, vcx) = cx.add_window_view(|window, cx| {
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let provider: Arc<dyn ModelProvider> =
                    Arc::new(OfflineProvider::with_batches(Vec::new()));
                let launch = build_offline_launch(&ws_root, &session_dir_path, Some(provider));
                spawn_session_bridge_with_launch(rt, launch, resume)
            },
            window,
            cx,
        )
    });

    wait_until(vcx, WAIT_TIMEOUT, "SessionOpened for resize test", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.session_id.is_some())
        })
    });

    // Resize to 1100px with both sidebar (248px) and inspector (420px) open.
    vcx.simulate_resize(size(px(1100.0), px(720.0)));
    shell.update(vcx, |s, cx| {
        s.app_state().update(cx, |state, cx| {
            state.set_sidebar_open(true, cx);
            state.set_inspector_open(true, cx);
        });
    });
    vcx.run_until_parked();

    // Drag inspector handle aggressively left -> clamped to 1100 - 252 - 372 - 4 = 472px.
    let insp_handle = vcx
        .debug_bounds("shell-resize-inspector")
        .expect("inspector resize handle");
    vcx.simulate_event(MouseDownEvent {
        position: insp_handle.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 1,
        first_mouse: false,
    });
    vcx.simulate_event(MouseMoveEvent {
        position: point(insp_handle.center().x - px(400.0), insp_handle.center().y),
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::none(),
    });
    vcx.run_until_parked();

    shell.read_with(vcx, |s, cx| {
        let insp_w = s.inspector().read(cx).width();
        assert!(
            (insp_w - 472.0).abs() < 1.0,
            "inspector width must clamp to leave CHAT_MIN_WIDTH, got {insp_w}"
        );
    });

    // Simulate pointer moving back WITHOUT pressed_button (e.g. released outside window):
    // drag must auto-clear instead of getting stuck.
    vcx.simulate_event(MouseMoveEvent {
        position: point(insp_handle.center().x + px(150.0), insp_handle.center().y),
        pressed_button: None,
        modifiers: Modifiers::none(),
    });
    vcx.run_until_parked();

    let width_after_release = shell.read_with(vcx, |s, cx| s.inspector().read(cx).width());
    assert!(
        (width_after_release - 472.0).abs() < 1.0,
        "mouse move with no pressed button must cancel stuck drag without resizing"
    );

    // Subsequent mouse move with Left pressed elsewhere must not drag because state was cleared.
    vcx.simulate_event(MouseMoveEvent {
        position: point(insp_handle.center().x + px(250.0), insp_handle.center().y),
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::none(),
    });
    vcx.run_until_parked();
    assert!(
        (shell.read_with(vcx, |s, cx| s.inspector().read(cx).width()) - width_after_release).abs()
            < 1.0
    );

    // Shrink window down to WINDOW_MIN_WIDTH (900px) -> composer stays cleanly left of inspector.
    vcx.simulate_resize(size(
        px(metrics::WINDOW_MIN_WIDTH),
        px(metrics::WINDOW_MIN_HEIGHT),
    ));
    vcx.run_until_parked();

    let drawer = vcx.debug_bounds("inspector-drawer").expect("drawer bounds");
    let context = vcx
        .debug_bounds("composer-context")
        .expect("composer context bounds");
    assert!(drawer.right() <= px(metrics::WINDOW_MIN_WIDTH));
    assert!(context.right() < drawer.left());

    shutdown_and_drain_bridges(&shell, vcx);
}

#[gpui::test]
fn event_batching_applies_high_frequency_stream_burst_cleanly(cx: &mut TestAppContext) {
    let ws = tempdir().expect("workspace tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    // Emit 200 rapid token chunks in a single turn to exercise bridge + shell batch draining.
    let mut burst = Vec::with_capacity(202);
    let mut expected = String::new();
    for i in 0..200 {
        let piece = format!("tok{i} ");
        expected.push_str(&piece);
        burst.push(Ok(ModelStreamEvent::TextDelta(piece)));
    }
    burst.push(Ok(ModelStreamEvent::Done {
        stop_reason: StopReason::EndTurn,
    }));

    let provider: Arc<dyn ModelProvider> = Arc::new(OfflineProvider::with_batches(vec![burst]));
    cx.update(|cx| {
        let _ = TokioRuntime::init_global(cx).expect("init TokioRuntime");
    });

    let provider_for_factory = Arc::clone(&provider);
    let (shell, vcx) = cx.add_window_view(|window, cx| {
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let launch = build_offline_launch(
                    &ws_root,
                    &session_dir_path,
                    Some(Arc::clone(&provider_for_factory)),
                );
                spawn_session_bridge_with_launch(rt, launch, resume)
            },
            window,
            cx,
        )
    });

    wait_until(vcx, WAIT_TIMEOUT, "SessionOpened for burst test", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.session_id.is_some())
        })
    });

    shell.update(vcx, |s, cx| {
        s.send_prompt("Stream 200 chunks".to_owned(), Vec::new(), cx);
    });

    wait_until(vcx, WAIT_TIMEOUT, "200-chunk burst TurnCompleted", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx).is_some_and(|session| {
                let model = &session.read(cx).model;
                !model.is_busy
                    && model.items.iter().any(|item| {
                        matches!(
                            item,
                            DesktopTranscriptItem::TurnFooter {
                                stop_reason: StopReason::EndTurn,
                                ..
                            }
                        )
                    })
            })
        })
    });

    shell.read_with(vcx, |s, cx| {
        let session = s.active_session(cx).expect("active session");
        let items = &session.read(cx).model.items;
        assert!(items.iter().any(|item| {
            matches!(
                item,
                DesktopTranscriptItem::AssistantText { markdown, .. } if markdown == &expected
            )
        }));
    });

    shutdown_and_drain_bridges(&shell, vcx);
}

#[gpui::test]
#[allow(clippy::too_many_lines)]
fn sidebar_file_manager_opens_preview_mentions_in_composer_and_confirms_delete(
    cx: &mut TestAppContext,
) {
    let ws = tempdir().expect("workspace tempdir");
    let session_dir = tempdir().expect("session tempdir");
    let session_dir_path = session_dir.path().to_path_buf();

    std::fs::create_dir(ws.path().join("src")).expect("create src");
    let sample_file = ws.path().join("src/demo.rs");
    std::fs::write(&sample_file, "pub const VALUE: u32 = 7;\n").expect("write demo.rs");
    let canonical_sample = std::fs::canonicalize(&sample_file).expect("canonical demo.rs");

    cx.update(|cx| {
        let _ = TokioRuntime::init_global(cx).expect("init TokioRuntime");
    });

    let (shell, vcx) = cx.add_window_view(|window, cx| {
        MainShell::new_with_bridge_factory(
            DesktopPreferences::default(),
            ws.path().to_path_buf(),
            move |rt, ws_root, resume| {
                let launch = build_offline_launch(&ws_root, &session_dir_path, None);
                spawn_session_bridge_with_launch(rt, launch, resume)
            },
            window,
            cx,
        )
    });

    wait_until(
        vcx,
        WAIT_TIMEOUT,
        "SessionOpened for file manager e2e",
        |vcx| {
            shell.read_with(vcx, |s, cx| {
                s.active_session(cx)
                    .is_some_and(|session| session.read(cx).model.session_id.is_some())
            })
        },
    );

    // Switch sidebar to Files tab.
    shell.update(vcx, |s, cx| {
        s.app_state()
            .update(cx, |state, cx| state.set_sidebar_tab(SidebarTab::Files, cx));
    });
    vcx.run_until_parked();

    // Open `src/demo.rs` from sidebar -> opens inspector drawer on FilePreview tab.
    shell.update(vcx, |s, cx| {
        s.sidebar().update(cx, |_sidebar, cx| {
            cx.emit(SidebarEvent::OpenFile(canonical_sample.clone()));
        });
    });
    vcx.run_until_parked();

    shell.read_with(vcx, |s, cx| {
        assert!(s.app_state().read(cx).inspector_open);
        assert_eq!(
            s.inspector().read(cx).active_pane_kind(),
            InspectorPaneKind::FilePreview
        );
    });

    // Reference `src/demo.rs` in chat while inspector is expanded -> collapses inspector and
    // inserts `@src/demo.rs ` into composer editor.
    shell.update(vcx, |s, cx| {
        s.inspector().update(cx, |_inspector, cx| {
            cx.emit(InspectorEvent::Expand(true));
        });
    });
    vcx.run_until_parked();
    shell.read_with(vcx, |s, _| {
        assert!(s.is_inspector_expanded());
    });

    shell.update(vcx, |s, cx| {
        s.inspector().update(cx, |_inspector, cx| {
            cx.emit(InspectorEvent::ReferencePathInChat {
                path: canonical_sample.clone(),
                relative_path: "src/demo.rs".to_owned(),
            });
        });
    });
    vcx.run_until_parked();

    shell.read_with(vcx, |s, cx| {
        assert!(
            !s.is_inspector_expanded(),
            "referencing a file from an expanded preview must collapse back to the composer"
        );
        assert_eq!(
            s.composer().read(cx).editor().read(cx).text(),
            "@src/demo.rs "
        );
    });

    // Starting an inline file rename on a mounted tree row and toggling Cmd+Shift+E back to
    // Threads cancels the edit (leaving disk untouched) and moves focus off the hidden editor.
    let canonical_src = std::fs::canonicalize(ws.path().join("src")).expect("canonical src");
    shell.update_in(vcx, |s, window, cx| {
        window.activate_window();
        let fm = s.sidebar().read(cx).file_manager().clone();
        fm.update(cx, |fm, cx| {
            fm.begin_rename(canonical_src.clone(), "src", true, 0, window, cx);
        });
    });
    vcx.run_until_parked();
    vcx.simulate_keystrokes("x");
    vcx.run_until_parked();
    vcx.dispatch_action(ToggleFileManager);
    vcx.run_until_parked();

    assert!(
        ws.path().join("src").is_dir(),
        "toggling file manager closed during inline rename must cancel without modifying disk"
    );
    shell.update_in(vcx, |s, window, cx| {
        assert_eq!(s.app_state().read(cx).sidebar_tab, SidebarTab::Threads);
        assert!(
            !s.sidebar().read(cx).has_focused_editor(window, cx),
            "toggling file manager closed must move focus off the hidden file-manager editor"
        );
    });

    // Switch back to Files tab and request delete -> opens ConfirmModal(DeleteWorkspacePath).
    shell.update(vcx, |s, cx| {
        s.app_state()
            .update(cx, |state, cx| state.set_sidebar_tab(SidebarTab::Files, cx));
        s.sidebar().update(cx, |_sidebar, cx| {
            cx.emit(SidebarEvent::RequestDeletePath {
                path: canonical_sample.clone(),
                relative_path: "src/demo.rs".to_owned(),
                is_dir: false,
            });
        });
    });
    vcx.run_until_parked();

    shell.read_with(vcx, |s, cx| {
        assert!(matches!(
            s.app_state().read(cx).active_modal,
            Some(ActiveModal::Confirm(ConfirmAction::DeleteWorkspacePath {
                ref relative_path,
                is_dir: false,
                ..
            })) if relative_path == "src/demo.rs"
        ));
    });

    // Confirm deletion -> removes file from disk and closes its open FilePreview tab.
    shell.update(vcx, |s, cx| {
        s.modal_host().update(cx, |_host, cx| {
            cx.emit(ModalEvent::DeleteWorkspacePath(canonical_sample.clone()));
        });
    });
    vcx.run_until_parked();

    assert!(!sample_file.exists());
    shell.read_with(vcx, |s, cx| {
        assert_eq!(
            s.inspector().read(cx).active_pane_kind(),
            InspectorPaneKind::Launcher
        );
    });

    shutdown_and_drain_bridges(&shell, vcx);
}
