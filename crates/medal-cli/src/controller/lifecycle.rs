//! 新建、切换、恢复和回退会话。
use super::{SessionController, build_provider_for_interactive_with_shared};
use crate::auth::normalize_provider_id;
use crate::config::{ApiKeySource, ResumeCliOverrides};
use crate::error::CliError;
use crate::render::{CommandSink, format_policy_mode};
use crate::wiring::{
    build_provider, build_provider_for_interactive, spawn_wired_session_prepared,
    spawn_wired_session_with_options,
};
use medal_app::ChangeKind;
use medal_app::sessions::resume::{
    PreparedResume, prepare_resume_session_with_entry, resolve_resumed_session_settings_from_state,
};
use medal_core::{PreparedSession, SessionState, SessionStore};
use medal_protocol::{EntryId, PolicyMode, SessionId, ThinkingConfig};
use medal_provider::UnconfiguredProvider;
use medal_store::JsonlSessionStore;
use std::sync::Arc;

impl SessionController {
    /// 开启一条全新空会话（`/new` / `/clear`）。
    pub async fn new_session<S: CommandSink>(
        &mut self,
        model_override: Option<&str>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let mut next_cfg = if let Some(spec) = model_override {
            self.resolve_live_model(spec).await?
        } else {
            self.cfg.clone()
        };
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.explicit_cli_model = false;
        next_cfg.explicit_cli_provider = false;
        next_cfg.explicit_cli_effort = false;
        next_cfg.explicit_cli_mode = false;
        let (provider, ready) = build_provider_for_interactive(&next_cfg)?;
        let opts = self.wiring_options();

        let next = spawn_wired_session_with_options(&next_cfg, provider, None, None, &opts).await?;
        self.wired.shutdown().await;
        self.wired = next;
        self.session_generation = self.session_generation.saturating_add(1);
        self.cfg = next_cfg;
        self.provider_ready = ready;
        renderer.set_pricing(self.cfg.catalog_entry.pricing);
        self.refresh_completion_snapshot();
        renderer.write_notice(&format!(
            "started fresh session {} (model={})",
            self.wired.session_id, self.cfg.model_id
        ))?;
        Ok(())
    }

    /// 切换并恢复另一条历史会话（`/resume <id>`），按 `[resume]` 配置自动对齐目标分支的模型、Provider、思考深度、策略模式与任务清单。
    #[allow(clippy::too_many_lines)]
    pub async fn switch_session<S: CommandSink>(
        &mut self,
        session_id: SessionId,
        fork_entry: Option<EntryId>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let mut next_cfg = self.cfg.clone();
        let mut warnings = Vec::new();
        let mut target_policy_mode = self.baseline_policy_mode;
        let current_is_ready = self.provider_ready && build_provider(&self.cfg).is_ok();
        let non_yolo_sandbox_enabled = if self.policy_mode == PolicyMode::Yolo {
            self.sandbox_before_yolo
                .unwrap_or_else(|| self.cfg.security.sandbox != Some(false))
        } else {
            self.cfg.sandbox_enabled
        };
        let overrides = ResumeCliOverrides {
            read_only: self.cfg.read_only,
            sandbox_enabled: non_yolo_sandbox_enabled,
            ..ResumeCliOverrides::default()
        };
        let store = JsonlSessionStore::new(&self.cfg.session_dir);
        let reloading_current = session_id == self.wired.session_id;
        let mut prepared_other: Option<PreparedResume> = None;
        let mut prepared_same: Option<(SessionState, medal_app::sessions::ResumedSessionSettings)> =
            None;

        if !self.cfg.ephemeral {
            let resumed = if reloading_current {
                let entries = store.load_entries(&session_id).await?;
                let state = SessionState::from_entries(session_id, entries)?;
                let settings = resolve_resumed_session_settings_from_state(
                    &state,
                    fork_entry,
                    &self.cfg.resume,
                    overrides,
                )?;
                let clone_settings = settings.clone();
                prepared_same = Some((state, settings));
                clone_settings
            } else {
                let prepared = prepare_resume_session_with_entry(
                    &store,
                    session_id,
                    fork_entry,
                    &self.cfg.resume,
                    overrides,
                )
                .await?;
                let clone_settings = prepared.settings.clone();
                prepared_other = Some(prepared);
                clone_settings
            };
            warnings.extend(resumed.warnings);

            if let Some(ref saved_model) = resumed.model {
                // 当历史会话未记录 provider（legacy 日志）时，始终重新按规范提供商解析，
                // 避免当前活跃自定义网关（同名模型）错误泄漏到旧会话。
                let should_resolve = saved_model != &self.cfg.model_id
                    || resumed.provider.is_none()
                    || resumed.provider.as_deref().is_some_and(|p| {
                        normalize_provider_id(p)
                            != normalize_provider_id(&self.cfg.catalog_entry.provider_id)
                    });
                if should_resolve {
                    let target_label = resumed
                        .provider
                        .as_deref()
                        .map_or_else(|| saved_model.clone(), |p| format!("{p}/{saved_model}"));
                    match self
                        .resolve_live_model_with_provider(resumed.provider.as_deref(), saved_model)
                        .await
                    {
                        Ok(candidate) => {
                            if build_provider(&candidate).is_ok() || !current_is_ready {
                                next_cfg = candidate;
                            } else {
                                warnings.push(format!(
                                    "resumed session model '{target_label}' has no configured credentials; keeping active model '{}/{}' (run /login or /model to switch)",
                                    self.cfg.catalog_entry.provider_id, self.cfg.model_id
                                ));
                            }
                        }
                        Err(err) => {
                            warnings.push(format!(
                                "failed to resolve resumed session model '{target_label}' ({err}); keeping active model '{}/{}'",
                                self.cfg.catalog_entry.provider_id, self.cfg.model_id
                            ));
                        }
                    }
                }
            }

            let desired_thinking = resumed
                .thinking
                .unwrap_or_else(|| self.baseline_thinking.clone());
            if next_cfg.catalog_entry.capabilities.supports_thinking
                || !desired_thinking.is_enabled()
            {
                next_cfg.thinking = desired_thinking;
            } else {
                next_cfg.thinking = ThinkingConfig::disabled();
            }

            if let Some(saved_mode) = resumed.policy_mode {
                target_policy_mode = saved_mode;
            }
        }

        if self.cfg.read_only {
            target_policy_mode = PolicyMode::Plan;
        } else if target_policy_mode == PolicyMode::Yolo && self.cfg.security.sandbox == Some(true)
        {
            warnings.push(
                "resumed session saved mode 'yolo' conflicts with CLI --sandbox/--full-auto and was clamped to 'standard'"
                    .to_owned(),
            );
            target_policy_mode = PolicyMode::Standard;
        } else if next_cfg.approval.provider != "human"
            && matches!(
                target_policy_mode,
                PolicyMode::Yolo | PolicyMode::BypassApprovals
            )
        {
            warnings.push(format!(
                "resumed session saved mode '{}' conflicts with delegated approver '{}' and was clamped to 'standard'",
                format_policy_mode(target_policy_mode),
                next_cfg.approval.provider
            ));
            target_policy_mode = PolicyMode::Standard;
        }
        next_cfg.policy_mode = target_policy_mode;
        if target_policy_mode == PolicyMode::Yolo && !self.cfg.read_only {
            next_cfg.sandbox_enabled = false;
        } else if self.policy_mode == PolicyMode::Yolo && target_policy_mode != PolicyMode::Yolo {
            next_cfg.sandbox_enabled = self
                .sandbox_before_yolo
                .unwrap_or_else(|| self.cfg.security.sandbox != Some(false));
        }
        next_cfg.explicit_cli_model = false;
        next_cfg.explicit_cli_provider = false;
        next_cfg.explicit_cli_effort = false;
        next_cfg.explicit_cli_mode = false;
        let (provider, ready) = build_provider_for_interactive_with_shared(
            &next_cfg,
            self.reusable_http_client_for(&next_cfg),
        )?;
        let opts = self.wiring_options();

        let next = if let Some(prepared) = prepared_other {
            let spawned =
                spawn_wired_session_prepared(&next_cfg, provider, prepared, &opts).await?;
            self.wired.shutdown().await;
            spawned
        } else if let Some((state, settings)) = prepared_same {
            // 重载当前会话本身时先释放当前 Actor 持有的会话写锁，再基于已回放状态重新获取锁并启动。
            self.wired.shutdown().await;
            let write_lock = store.acquire_write_lock(&session_id).await?;
            let prepared = PreparedResume {
                session: PreparedSession::new(state, write_lock)?,
                fork_entry,
                settings,
            };
            spawn_wired_session_prepared(&next_cfg, provider, prepared, &opts).await?
        } else {
            let spawned = spawn_wired_session_with_options(
                &next_cfg,
                provider,
                Some(session_id),
                fork_entry,
                &opts,
            )
            .await?;
            self.wired.shutdown().await;
            spawned
        };
        self.wired = next;
        self.session_generation = self.session_generation.saturating_add(1);
        self.policy_mode = next_cfg.policy_mode;
        if self.policy_mode == PolicyMode::Yolo {
            self.yolo_confirmed = true;
        } else {
            self.sandbox_before_yolo = None;
            self.mode_before_yolo = None;
        }
        self.previous_non_plan_mode =
            (self.policy_mode != PolicyMode::Plan).then_some(self.policy_mode);
        self.cfg = next_cfg;
        self.provider_ready = ready;
        renderer.set_pricing(self.cfg.catalog_entry.pricing);
        self.refresh_completion_snapshot();
        renderer.write_notice(&format!(
            "resumed session {} (model={}/{}, mode={}, head={:?})",
            self.wired.session_id,
            self.cfg.catalog_entry.provider_id,
            self.cfg.model_id,
            format_policy_mode(self.policy_mode),
            self.wired.head_entry_id
        ))?;
        for warn in warnings {
            renderer.write_notice(&warn)?;
        }
        Ok(())
    }

    /// 在 `/fork` 或 `/rewind` 切换活跃分支后，从运行时权威快照同步思考配置、策略模式、模型/Provider 与任务清单。
    pub async fn sync_after_fork(&mut self) -> Result<medal_core::SessionSnapshot, CliError> {
        self.sync_after_fork_with_warnings()
            .await
            .map(|(snap, _)| snap)
    }

    /// 同 [`Self::sync_after_fork`]，同时返回同步过程中产生的凭据或回退告警，供 REPL 与 TUI 呈现。
    pub async fn sync_after_fork_with_warnings(
        &mut self,
    ) -> Result<(medal_core::SessionSnapshot, Vec<String>), CliError> {
        Box::pin(self.sync_after_fork_inner()).await
    }

    #[allow(clippy::too_many_lines)]
    async fn sync_after_fork_inner(
        &mut self,
    ) -> Result<(medal_core::SessionSnapshot, Vec<String>), CliError> {
        let prev_mode = self.policy_mode;
        let prev_sandbox = self.cfg.sandbox_enabled;
        let mut snap = self.wired.handle.snapshot().await?;
        let mut warnings = Vec::new();
        self.wired.head_entry_id = snap.head_entry_id;
        self.wired.todo_store().set(snap.todos.clone());
        self.cfg.thinking = snap.thinking.clone();

        // 若回退分支保存了 YOLO 但当前进程锁定只读或 CLI 锁定了 OS 沙箱，强制钳制回安全模式
        if snap.policy_mode == PolicyMode::Yolo
            && (self.cfg.read_only || self.cfg.security.sandbox == Some(true))
        {
            let clamped = if self.cfg.read_only {
                PolicyMode::Plan
            } else {
                PolicyMode::Standard
            };
            warnings.push(format!(
                "rewound branch mode 'yolo' conflicts with CLI sandbox lock and was clamped to '{}'",
                format_policy_mode(clamped)
            ));
            let _ = self.wired.handle.set_policy_mode(clamped).await;
            snap.policy_mode = clamped;
        }

        let desired_sandbox = if snap.policy_mode == PolicyMode::Yolo && !self.cfg.read_only {
            false
        } else if prev_mode == PolicyMode::Yolo && snap.policy_mode != PolicyMode::Yolo {
            self.sandbox_before_yolo
                .unwrap_or_else(|| self.cfg.security.sandbox != Some(false))
        } else {
            prev_sandbox
        };
        let sandbox_changed = desired_sandbox != prev_sandbox;

        self.cfg.policy_mode = snap.policy_mode;
        self.policy_mode = snap.policy_mode;
        self.previous_non_plan_mode =
            (snap.policy_mode != PolicyMode::Plan).then_some(snap.policy_mode);

        // Actor 已按启动参数处理模型锁，历史分支中的 provider 不能覆盖运行时选择。
        let effective_provider = snap.provider.clone();
        let provider_changed = effective_provider.as_deref().is_some_and(|p| {
            normalize_provider_id(p) != normalize_provider_id(&self.cfg.catalog_entry.provider_id)
        });
        let model_changed = snap.model != self.cfg.model_id;
        if model_changed || provider_changed {
            match self
                .resolve_live_model_with_provider(effective_provider.as_deref(), &snap.model)
                .await
            {
                Ok(mut target_cfg) => {
                    target_cfg.thinking = snap.thinking.clone();
                    target_cfg.policy_mode = snap.policy_mode;
                    target_cfg.sandbox_enabled = desired_sandbox;
                    match self.reconfigure_live_with_options(target_cfg, false).await {
                        Ok(()) => {
                            if !self.provider_ready {
                                warnings.push(format!(
                                    "rewound to model '{}/{}' without configured credentials (run /login or /model to switch)",
                                    self.cfg.catalog_entry.provider_id, self.cfg.model_id
                                ));
                            }
                        }
                        Err(err) => {
                            let warn = self
                                .install_unconfigured_after_fork_failure(
                                    &snap,
                                    effective_provider.as_deref(),
                                    &err.to_string(),
                                )
                                .await;
                            warnings.push(warn);
                        }
                    }
                }
                Err(err) => {
                    let warn = self
                        .install_unconfigured_after_fork_failure(
                            &snap,
                            effective_provider.as_deref(),
                            &err.to_string(),
                        )
                        .await;
                    warnings.push(warn);
                }
            }
        } else if sandbox_changed {
            // 跨越 YOLO 边界时即使模型未变，也必须热切换 live ExecutionSandbox（恢复或关闭 OS 沙箱）
            let mut target_cfg = self.cfg.clone();
            target_cfg.policy_mode = snap.policy_mode;
            target_cfg.sandbox_enabled = desired_sandbox;
            let live_provider = self.wired.provider();
            Box::pin(self.commit_runtime(
                target_cfg,
                medal_app::ChangeKind::RestoreBranch,
                live_provider,
                self.provider_ready,
            ))
            .await?;
            self.refresh_default_prompt_live().await;
        }

        if self.policy_mode == PolicyMode::Yolo {
            self.yolo_confirmed = true;
            if prev_mode != PolicyMode::Yolo {
                self.sandbox_before_yolo = Some(prev_sandbox);
                self.mode_before_yolo = Some(prev_mode);
            }
        } else if prev_mode == PolicyMode::Yolo {
            self.sandbox_before_yolo = None;
            self.mode_before_yolo = None;
        }
        self.refresh_completion_snapshot();
        Ok((snap, warnings))
    }

    async fn install_unconfigured_after_fork_failure(
        &mut self,
        snap: &medal_core::SessionSnapshot,
        provider_hint: Option<&str>,
        detail: &str,
    ) -> String {
        let mut fallback_cfg = self.cfg.clone();
        let entry = crate::config::build_effective_catalog_entry(
            &self.catalog,
            provider_hint,
            &snap.model,
            None,
        );
        let provider_id = entry.provider_id.clone();
        fallback_cfg.model_id.clone_from(&snap.model);
        fallback_cfg.catalog_entry = entry;
        fallback_cfg.api_key = None;
        fallback_cfg.api_key_source = ApiKeySource::Missing;
        fallback_cfg.thinking = snap.thinking.clone();
        fallback_cfg.policy_mode = snap.policy_mode;

        let provider: Arc<dyn medal_core::ModelProvider> = Arc::new(UnconfiguredProvider::new(
            &provider_id,
            &snap.model,
            fallback_cfg.catalog_entry.capabilities.clone(),
            detail.to_owned(),
        ));
        if let Err(err) = self
            .commit_runtime(fallback_cfg, ChangeKind::RestoreBranch, provider, false)
            .await
        {
            self.provider_ready = false;
            return format!(
                "rewound to {provider_id}/{} but failed to initialize provider ({detail}) and install fallback ({err}); run /login or /model to reconfigure",
                snap.model
            );
        }
        format!(
            "rewound to model '{provider_id}/{}' but failed to initialize provider ({detail}); run /login or /model to reconfigure",
            snap.model
        )
    }
}
