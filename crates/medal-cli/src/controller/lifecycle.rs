//! 新建、切换、恢复和回退会话。
use super::SessionController;
use crate::config::ResolvedConfig;
use crate::error::CliError;
use crate::render::{CommandSink, format_policy_mode};
use medal_bootstrap::{client::Launch, lifecycle::TerminalSwitch};
use medal_protocol::{EntryId, PolicyMode, SessionId};

impl SessionController {
    /// 开启一条全新空会话（`/new` / `/clear`）。
    pub async fn new_session<S: CommandSink>(
        &mut self,
        model_override: Option<&str>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let mut cfg = if let Some(spec) = model_override {
            self.resolve_live_model(spec).await?
        } else {
            self.cfg.clone()
        };
        cfg.policy_mode = self.policy_mode;
        if let Some(enabled) = self.pending_memory_reload {
            cfg.load_project_memory = enabled;
            medal_bootstrap::prompt::refresh_context(&mut cfg);
        }
        self.replace_session(cfg, None, renderer).await
    }

    /// 切换并恢复另一条历史会话或指定分支。
    pub async fn switch_session<S: CommandSink>(
        &mut self,
        session_id: SessionId,
        fork_entry: Option<EntryId>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        self.replace_session(self.cfg.clone(), Some((session_id, fork_entry)), renderer)
            .await
    }

    async fn replace_session<S: CommandSink>(
        &mut self,
        config: ResolvedConfig,
        target: Option<(SessionId, Option<EntryId>)>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let launch = Launch {
            config,
            options: self.wiring_options(),
            provider: None,
            allow_unconfigured: false,
        };
        let switch = TerminalSwitch {
            current: &self.wired,
            current_config: &self.cfg,
            provider_ready: self.provider_ready,
            sandbox_before_yolo: self.sandbox_before_yolo,
            baseline_mode: self.baseline_policy_mode,
            baseline_thinking: &self.baseline_thinking,
        };
        let ready = Box::pin(switch.open(launch, target)).await?;
        let retired =
            ready
                .change
                .publish(&mut self.wired, &mut self.session_generation, ready.wired);
        self.cfg = ready.launch.config;
        if let Some(catalog) = ready.launch.options.catalog {
            self.catalog = catalog;
        }
        self.provider_ready = ready.provider_ready;
        self.policy_mode = self.cfg.policy_mode;
        self.sandbox_before_yolo = ready.sandbox_before_yolo;
        if target.is_some() {
            if self.policy_mode == PolicyMode::Yolo {
                self.yolo_confirmed = true;
            } else {
                self.mode_before_yolo = None;
            }
            self.previous_non_plan_mode =
                (self.policy_mode != PolicyMode::Plan).then_some(self.policy_mode);
        }
        if target.is_none() && self.pending_memory_reload.is_some() {
            self.publish_commands();
        } else {
            self.refresh_completion_snapshot();
        }
        if let Some(old) = retired {
            old.shutdown().await;
        }
        renderer.set_pricing(self.cfg.catalog_entry.pricing);
        let notice = if target.is_some() {
            format!(
                "resumed session {} (model={}/{}, mode={}, head={:?})",
                self.wired.session_id,
                self.cfg.catalog_entry.provider_id,
                self.cfg.model_id,
                format_policy_mode(self.policy_mode),
                self.wired.head_entry_id
            )
        } else {
            format!(
                "started fresh session {} (model={})",
                self.wired.session_id, self.cfg.model_id
            )
        };
        renderer.write_notice(&notice)?;
        for warning in ready.warnings {
            renderer.write_notice(&warning)?;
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
