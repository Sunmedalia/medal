//! Offline end-to-end `#[gpui::test]` integration suite for [`MainShell`].

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream;
use gpui::{TestAppContext, VisualTestContext};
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
use medal_desktop::state::AppState;
use medal_desktop::state::types::{
    ActiveModal, ConfirmAction, DesktopPreferences, DesktopTranscriptItem,
};
use medal_desktop::ui::modals::ModalEvent;
use medal_desktop::ui::shell::MainShell;
use medal_protocol::{PolicyMode, StopReason, TokenUsage};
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

#[gpui::test]
fn unconfigured_cold_launch_opens_required_auth_modal(cx: &mut TestAppContext) {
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
        assert_eq!(
            s.app_state().read(cx).active_modal,
            Some(ActiveModal::Auth {
                initial_provider: None,
                required: true,
            })
        );
        assert!(
            !s.modal_host().read(cx).can_dismiss(cx),
            "required unconfigured auth modal must not be dismissible before provider is ready"
        );
    });

    shell.update(vcx, |s, _cx| s.shutdown_all_tabs());
    vcx.run_until_parked();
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
            "configured cold launch should not open auth modal"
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

    shell.update(vcx, |s, _cx| s.shutdown_all_tabs());
    vcx.run_until_parked();
}

#[gpui::test]
#[allow(clippy::too_many_lines)]
fn multi_tab_create_switch_and_close_shuts_down_closed_tab_bridge(cx: &mut TestAppContext) {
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
                        Ok(ModelStreamEvent::TextDelta("tab reply".to_owned())),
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

    let tab1_id = shell.read_with(vcx, |s, cx| {
        s.app_state().read(cx).active_tab.expect("initial tab1 id")
    });

    wait_until(vcx, WAIT_TIMEOUT, "tab 1 SessionOpened", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.active_session(cx)
                .is_some_and(|session| session.read(cx).model.session_id.is_some())
        })
    });

    let tab1_session = shell.read_with(vcx, |s, cx| s.active_session(cx).expect("tab1 session"));

    // Open a second tab in workspace B.
    let tab2_id = shell.update_in(vcx, |s, window, cx| {
        s.open_workspace_tab(ws_b.path().to_path_buf(), None, window, cx)
    });
    assert_ne!(tab1_id, tab2_id);

    wait_until(vcx, WAIT_TIMEOUT, "tab 2 SessionOpened", |vcx| {
        shell.read_with(vcx, |s, cx| {
            s.app_state().read(cx).active_tab == Some(tab2_id)
                && s.active_session(cx)
                    .is_some_and(|session| session.read(cx).model.session_id.is_some())
        })
    });

    let (tab2_session, tab2_session_id) = shell.read_with(vcx, |s, cx| {
        let session = s.active_session(cx).expect("tab2 session");
        let sid = session.read(cx).model.session_id.expect("tab2 session_id");
        assert_eq!(s.app_state().read(cx).tabs.len(), 2);
        assert_eq!(s.chat().read(cx).session(), &session);
        (session, sid)
    });

    // Complete a turn on tab 2 so its session JSONL file & write lock are acquired on disk.
    shell.update(vcx, |s, cx| {
        s.send_prompt("hello tab 2".to_owned(), Vec::new(), cx);
    });
    wait_until(vcx, WAIT_TIMEOUT, "tab 2 TurnCompleted", |vcx| {
        tab2_session.read_with(vcx, |vm, _cx| {
            !vm.model.is_busy
                && vm
                    .model
                    .items
                    .iter()
                    .any(|item| matches!(item, DesktopTranscriptItem::TurnFooter { .. }))
        })
    });

    // Switch back to tab 1 and verify ChatView rebinds immediately.
    let switched_to_1 = shell.update_in(vcx, |s, window, cx| s.select_tab(tab1_id, window, cx));
    assert!(switched_to_1);
    shell.read_with(vcx, |s, cx| {
        assert_eq!(s.app_state().read(cx).active_tab, Some(tab1_id));
        assert_eq!(s.chat().read(cx).session(), &tab1_session);
    });

    // Switch to tab 2, then close tab 2 and verify bridge shutdown + lock release.
    let switched_to_2 = shell.update_in(vcx, |s, window, cx| s.select_tab(tab2_id, window, cx));
    assert!(switched_to_2);
    let closed_tab2 = shell.update_in(vcx, |s, window, cx| s.close_tab(tab2_id, window, cx));
    assert!(closed_tab2);

    shell.read_with(vcx, |s, cx| {
        assert_eq!(s.app_state().read(cx).tabs.len(), 1);
        assert_eq!(s.app_state().read(cx).active_tab, Some(tab1_id));
        assert_eq!(s.chat().read(cx).session(), &tab1_session);
        assert!(s.tab_bridge_is_closed(tab2_id).is_none());
    });

    let tab2_bridge = captured_bridges
        .lock()
        .expect("lock bridges")
        .get(1)
        .expect("tab2 bridge")
        .1
        .clone();

    wait_until(vcx, WAIT_TIMEOUT, "tab 2 bridge closed", |_vcx| {
        tab2_bridge.is_closed()
    });

    // Verify tab 2's session write lock on disk has been cleanly released.
    let session_dir_verify = session_dir.path().to_path_buf();
    rt.handle().block_on(async move {
        let store = JsonlSessionStore::new(&session_dir_verify);
        let lock = store
            .acquire_write_lock(&tab2_session_id)
            .await
            .expect("closed tab's session write lock must be released");
        drop(lock);
    });

    // Tab 1's bridge remains live until explicit shutdown.
    assert_eq!(
        shell.read_with(vcx, |s, _| s.tab_bridge_is_closed(tab1_id)),
        Some(false)
    );
    shell.update(vcx, |s, _cx| s.shutdown_all_tabs());
    vcx.run_until_parked();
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

    // Attempting to enter PolicyMode::Yolo must open ConfirmAction::EnableYoloMode and NOT bypass.
    shell.update(vcx, |s, cx| {
        s.request_policy_mode(PolicyMode::Yolo, cx);
    });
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

    shell.update(vcx, |s, _cx| s.shutdown_all_tabs());
    vcx.run_until_parked();
}
