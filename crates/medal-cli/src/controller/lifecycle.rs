//! 新建、切换、恢复和回退会话。
use super::{SessionController, build_provider_for_interactive_with_shared};
use crate::auth::normalize_provider_id;
use crate::config::ResumeCliOverrides;
use crate::error::CliError;
use crate::render::{CommandSink, format_policy_mode};
use crate::wiring::{
    build_provider, build_provider_for_interactive, spawn_wired_session_with_options,
};
use medal_app::resume::PreparedSwitch;
use medal_protocol::{EntryId, PolicyMode, SessionId};
use medal_store::JsonlSessionStore;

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
        let prepared = if self.cfg.ephemeral {
            None
        } else {
            Some(
                PreparedSwitch::prepare(
                    &JsonlSessionStore::new(&self.cfg.session_dir),
                    Some(self.wired.session_id),
                    session_id,
                    fork_entry,
                    &self.cfg.resume,
                    overrides,
                )
                .await?,
            )
        };
        if let Some(switch) = &prepared {
            let resumed = switch.settings();
            if let Some(note) =
                medal_bootstrap::workspace::recovery_notice(&self.cfg.session_dir, switch.state())
                    .await
            {
                warnings.push(note);
            }
            warnings.extend_from_slice(&resumed.warnings);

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
                .clone()
                .unwrap_or_else(|| self.baseline_thinking.clone());
            next_cfg.thinking = medal_app::resume::compatible_thinking(
                desired_thinking,
                next_cfg.catalog_entry.capabilities.supports_thinking,
            );
            if let Some(saved_mode) = resumed.policy_mode {
                target_policy_mode = saved_mode;
            }
        }

        target_policy_mode = medal_app::resume::constrain_mode(
            target_policy_mode,
            self.cfg.read_only,
            self.cfg.security.sandbox == Some(true),
            &next_cfg.approval.provider,
            &mut warnings,
        );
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

        let reloading = matches!(prepared, Some(PreparedSwitch::Reload { .. }));
        let next = if let Some(switch) = prepared {
            medal_bootstrap::wiring::spawn_session_switch(
                &next_cfg,
                provider,
                Some(&self.wired),
                switch,
                &opts,
            )
            .await?
        } else {
            spawn_wired_session_with_options(
                &next_cfg,
                provider,
                Some(session_id),
                fork_entry,
                &opts,
            )
            .await?
        };
        if !reloading {
            self.wired.shutdown().await;
        }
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
        // Preserve the public full-snapshot API. Interactive paths only consume warnings.
        let warnings = self.sync_branch().await?;
        Ok((self.wired.handle.snapshot().await?, warnings))
    }

    pub(crate) async fn sync_branch(&mut self) -> Result<Vec<String>, CliError> {
        let previous = self.policy_mode;
        let host = medal_bootstrap::branch::Host::Terminal {
            catalog: &mut self.catalog,
            auth: &self.auth_store,
            global: self.global_cfg.as_ref(),
            project: self.project_cfg.as_ref(),
        };
        let result = Box::pin(medal_bootstrap::branch::sync(
            &mut self.wired,
            &mut self.cfg,
            self.sandbox_before_yolo,
            host,
        ))
        .await
        .inspect_err(|_| self.provider_ready = false)?;
        if let Some(ready) = result.provider_ready {
            self.provider_ready = ready;
            self.refresh_completion_snapshot();
        }
        self.policy_mode = self.cfg.policy_mode;
        self.previous_non_plan_mode =
            (self.policy_mode != PolicyMode::Plan).then_some(self.policy_mode);
        self.sandbox_before_yolo = result.sandbox_before_yolo;
        if self.policy_mode == PolicyMode::Yolo {
            self.yolo_confirmed = true;
            if previous != PolicyMode::Yolo {
                self.mode_before_yolo = Some(previous);
            }
        } else if previous == PolicyMode::Yolo {
            self.mode_before_yolo = None;
        }
        Ok(result.warnings)
    }
}
