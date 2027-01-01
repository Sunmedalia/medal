//! 会话恢复与分叉规则，供启动恢复（`--resume` / `-c` / `medal resume`）与交互切换（`/resume` / 选择器）共用。
//!
//! 通过 [`PreparedResume`] 复用单次读取与回放后的 [`medal_core::PreparedSession`]（含独占写入锁），
//! 在同一版本的 [`SessionState`] 上完成配置解析与运行时启动，消除重复读盘与回放。

use medal_core::{AgentRuntime, PreparedSession, SessionState, SessionStore, ThinkingConfig};
use medal_protocol::{EntryId, PolicyMode, SessionEntry, SessionId, TodoItem};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::session::SessionChange;
use crate::settings::format_policy_mode;

use super::history::resolve_entry_id_prefix;

const fn default_true() -> bool {
    true
}

/// TOML `[resume]` 配置文件节（区分未配置与显式配置以便 `project > global > default` 合并）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeFileConfig {
    /// 恢复会话时是否还原会话持久化的模型与 Provider（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_model: Option<bool>,
    /// 恢复会话时是否还原会话持久化的推理/思考档位（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_effort: Option<bool>,
    /// 恢复会话时是否还原会话持久化的策略模式（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_mode: Option<bool>,
    /// 恢复会话时是否自动还原 `BypassApprovals` / `Yolo` 模式（默认 `true`；设为 `false` 则降级为 `Standard` 并告警）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_bypass_modes: Option<bool>,
}

/// 合并四级来源后的生效会话恢复偏好配置（全部默认 `true`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeConfig {
    /// 恢复会话时是否还原模型与 Provider（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_model: bool,
    /// 恢复会话时是否还原推理/思考档位（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_effort: bool,
    /// 恢复会话时是否还原策略模式（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_mode: bool,
    /// 恢复会话时是否允许自动还原高危 Bypass 模式（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_bypass_modes: bool,
}

impl Default for ResumeConfig {
    fn default() -> Self {
        Self {
            restore_model: true,
            restore_effort: true,
            restore_mode: true,
            restore_bypass_modes: true,
        }
    }
}

impl ResumeConfig {
    /// 按 `项目 .medal.toml > 全局 config.toml > 默认 true` 合并 `[resume]` 配置。
    pub fn merge(proj: Option<&ResumeFileConfig>, glob: Option<&ResumeFileConfig>) -> Self {
        let def = Self::default();
        Self {
            restore_model: proj
                .and_then(|r| r.restore_model)
                .or_else(|| glob.and_then(|r| r.restore_model))
                .unwrap_or(def.restore_model),
            restore_effort: proj
                .and_then(|r| r.restore_effort)
                .or_else(|| glob.and_then(|r| r.restore_effort))
                .unwrap_or(def.restore_effort),
            restore_mode: proj
                .and_then(|r| r.restore_mode)
                .or_else(|| glob.and_then(|r| r.restore_mode))
                .unwrap_or(def.restore_mode),
            restore_bypass_modes: proj
                .and_then(|r| r.restore_bypass_modes)
                .or_else(|| glob.and_then(|r| r.restore_bypass_modes))
                .unwrap_or(def.restore_bypass_modes),
        }
    }
}

/// 调用方对恢复会话设置的 CLI 覆盖约束。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeCliOverrides {
    /// `--sandbox read-only` 或 `medal review` 硬约束（始终强制 `PolicyMode::Plan`）。
    pub read_only: bool,
    /// 当前是否启用 OS 沙箱（未启用时 `BypassApprovals` / `--full-auto` 必须降级为 `Standard`）。
    pub sandbox_enabled: bool,
    /// 是否通过 CLI 显式指定了 `--model`（不含 `MEDAL_MODEL` 环境变量）。
    pub explicit_model: bool,
    /// 是否通过 CLI 显式指定了 `--provider`（不含 `MEDAL_PROVIDER` 环境变量）。
    pub explicit_provider: bool,
    /// 是否通过 CLI 显式指定了 `--effort`。
    pub explicit_effort: bool,
    /// 是否通过 CLI 显式指定了 `--mode` / `--permission-mode` / `--full-auto` / `--yolo`。
    pub explicit_mode: bool,
}

impl Default for ResumeCliOverrides {
    fn default() -> Self {
        Self {
            read_only: false,
            sandbox_enabled: true,
            explicit_model: false,
            explicit_provider: false,
            explicit_effort: false,
            explicit_mode: false,
        }
    }
}

/// 经统一优先级解析后的待恢复会话目标设置与安全告警。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumedSessionSettings {
    /// 恢复目标的 Provider 标识（如有，用于消除多网关同名模型歧义）。
    pub provider: Option<String>,
    /// 恢复目标的模型 ID（如有）。
    pub model: Option<String>,
    /// 恢复目标的推理/思考配置（如有，含显式 `disabled`）。
    pub thinking: Option<ThinkingConfig>,
    /// 恢复目标的策略模式（已受 `read_only`、`restore_mode` 与 `restore_bypass_modes` 约束）。
    pub policy_mode: Option<PolicyMode>,
    /// 恢复目标活跃分支上的任务清单快照。
    pub todos: Vec<TodoItem>,
    /// 恢复过程中产生的安全降级或提示告警。
    pub warnings: Vec<String>,
}

/// 单次读盘与单次回放后产出的可复用会话恢复结果。
///
/// 持有 [`PreparedSession`]（已重建 [`SessionState`] + 独占写入锁），可直接移交给
/// [`AgentRuntime::resume_prepared`] 启动后台运行时，避免配置解析与运行时启动各自重复读盘回放。
#[derive(Debug)]
pub struct PreparedResume {
    /// 预加载并持有独占写锁的内核会话状态。
    pub session: PreparedSession,
    /// 若请求了分叉恢复，解析完成的精确分叉目标节点 ID。
    pub fork_entry: Option<EntryId>,
    /// 在同一版本 [`SessionState`] 上解析出的目标设置与告警。
    pub settings: ResumedSessionSettings,
}

/// Mode and sandbox state to install after resolving the target model.
/// The sandbox baseline is the setting that applies outside YOLO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumePolicy {
    pub mode: PolicyMode,
    pub sandbox_enabled: bool,
    pub sandbox_before_yolo: Option<bool>,
}

impl ResumePolicy {
    pub fn plan(
        saved: Option<PolicyMode>,
        baseline: PolicyMode,
        sandbox: bool,
        constraints: crate::settings::PolicyConstraints<'_>,
        warnings: &mut Vec<String>,
    ) -> Self {
        let mode =
            constraints.restored_mode(saved.unwrap_or(baseline), "resumed session", warnings);
        let sandbox = constraints.sandbox_lock.unwrap_or(sandbox);
        Self {
            mode,
            sandbox_enabled: mode != PolicyMode::Yolo && sandbox,
            sandbox_before_yolo: (mode == PolicyMode::Yolo).then_some(sandbox),
        }
    }
}

/// A different session needs a new lease. For a reload, keep the existing actor's
/// lease until its HEAD and entry count are rechecked at handoff.
#[derive(Debug)]
pub enum PreparedSwitch {
    Resume(Box<PreparedResume>),
    Reload {
        state: Box<SessionState>,
        settings: Box<ResumedSessionSettings>,
        fork: Option<EntryId>,
    },
}

impl PreparedSwitch {
    pub async fn prepare(
        store: &dyn SessionStore,
        current: Option<SessionId>,
        requested: SessionId,
        fork: Option<EntryId>,
        config: &ResumeConfig,
        overrides: ResumeCliOverrides,
    ) -> Result<Self, AppError> {
        let change = SessionChange::plan(current, Some(requested));
        if !matches!(change, SessionChange::Reload(_)) {
            let prepared =
                prepare_resume_session_with_entry(store, requested, fork, config, overrides)
                    .await?;
            return Ok(Self::Resume(Box::new(prepared)));
        }
        let entries = store.load_entries(&requested).await?;
        let state = SessionState::from_entries(requested, entries)?;
        let settings =
            resolve_resumed_session_settings_from_state(&state, fork, config, overrides)?;
        Ok(Self::Reload {
            state: Box::new(state),
            settings: Box::new(settings),
            fork,
        })
    }

    pub fn state(&self) -> &SessionState {
        match self {
            Self::Resume(prepared) => prepared.session.state(),
            Self::Reload { state, .. } => state,
        }
    }

    pub fn settings(&self) -> &ResumedSessionSettings {
        match self {
            Self::Resume(prepared) => &prepared.settings,
            Self::Reload { settings, .. } => settings,
        }
    }
}

impl PreparedResume {
    /// 返回目标会话 ID。
    pub const fn session_id(&self) -> SessionId {
        self.session.session_id()
    }
}

/// 在已重建的 [`SessionState`] 上直接解析恢复设置（零克隆、零重复回放）。
///
/// 若传入 `fork_entry`，仅沿目标节点祖先路径推导元数据，不修改 `state` 自身 `HEAD`，
/// 以便后续运行时启动后正常持久化 `BranchSwitched` 审计节点。
pub fn resolve_resumed_session_settings_from_state(
    state: &SessionState,
    fork_entry: Option<EntryId>,
    resume_cfg: &ResumeConfig,
    overrides: ResumeCliOverrides,
) -> Result<ResumedSessionSettings, AppError> {
    if state.is_empty() {
        return Err(AppError::Config(format!(
            "missing session root for '{}'",
            state.session_id()
        )));
    }
    let session_id = state.session_id();
    let (branch_provider, branch_model, branch_thinking, branch_mode, branch_todos) =
        if let Some(target_entry) = fork_entry {
            let meta = state.branch_metadata_at(target_entry)?;
            (
                meta.provider,
                meta.model,
                meta.thinking,
                meta.policy_mode,
                meta.todos,
            )
        } else {
            (
                state.provider().map(str::to_owned),
                state.model().map(str::to_owned),
                state.thinking().cloned(),
                state.policy_mode(),
                state.todos().to_vec(),
            )
        };

    let mut warnings = Vec::new();
    let (provider, model) =
        if resume_cfg.restore_model && !overrides.explicit_model && !overrides.explicit_provider {
            (branch_provider, branch_model)
        } else {
            (None, None)
        };

    let thinking = if resume_cfg.restore_effort && !overrides.explicit_effort {
        branch_thinking
    } else {
        None
    };

    let policy_mode = if overrides.read_only {
        Some(PolicyMode::Plan)
    } else if overrides.explicit_mode || !resume_cfg.restore_mode {
        None
    } else if let Some(saved_mode) = branch_mode {
        if matches!(saved_mode, PolicyMode::BypassApprovals | PolicyMode::Yolo)
            && !resume_cfg.restore_bypass_modes
        {
            warnings.push(format!(
                "resumed session {} saved mode '{}' was clamped to 'standard' (set [resume].restore_bypass_modes = true to auto-restore)",
                session_id,
                format_policy_mode(saved_mode)
            ));
            Some(PolicyMode::Standard)
        } else if saved_mode == PolicyMode::BypassApprovals && !overrides.sandbox_enabled {
            warnings.push(format!(
                "resumed session {session_id} saved mode 'auto' (--full-auto) requires OS sandbox and was clamped to 'standard'"
            ));
            Some(PolicyMode::Standard)
        } else {
            Some(saved_mode)
        }
    } else {
        None
    };

    Ok(ResumedSessionSettings {
        provider,
        model,
        thinking,
        policy_mode,
        todos: branch_todos,
        warnings,
    })
}

/// 获取独占会话写锁并单次读取/回放日志，完成可选分叉前缀解析与恢复设置计算，返回可复用 [`PreparedResume`]。
pub async fn prepare_resume_session(
    store: &dyn SessionStore,
    session_id: SessionId,
    fork_query: Option<&str>,
    resume_cfg: &ResumeConfig,
    overrides: ResumeCliOverrides,
) -> Result<PreparedResume, AppError> {
    let session = AgentRuntime::prepare_resume(session_id, store).await?;
    let fork_entry = if let Some(query) = fork_query {
        if let Ok(exact) = query.trim().parse::<EntryId>() {
            Some(exact)
        } else {
            let branch = session.state().active_branch()?;
            Some(resolve_entry_id_prefix(&branch, query)?)
        }
    } else {
        None
    };
    let settings = resolve_resumed_session_settings_from_state(
        session.state(),
        fork_entry,
        resume_cfg,
        overrides,
    )?;
    Ok(PreparedResume {
        session,
        fork_entry,
        settings,
    })
}

/// 同 [`prepare_resume_session`]，接收已解析好的精确 [`EntryId`]（供交互式 `/resume` 与选择器复用）。
pub async fn prepare_resume_session_with_entry(
    store: &dyn SessionStore,
    session_id: SessionId,
    fork_entry: Option<EntryId>,
    resume_cfg: &ResumeConfig,
    overrides: ResumeCliOverrides,
) -> Result<PreparedResume, AppError> {
    let session = AgentRuntime::prepare_resume(session_id, store).await?;
    let settings = resolve_resumed_session_settings_from_state(
        session.state(),
        fork_entry,
        resume_cfg,
        overrides,
    )?;
    Ok(PreparedResume {
        session,
        fork_entry,
        settings,
    })
}

/// 统一的会话恢复设置解析入口（从原始条目序列构建并解析，保留以兼容既有单测与调用方）。
///
/// 严格执行以下优先级链：
/// 1. 硬约束：`--sandbox read-only` → 始终为 `PolicyMode::Plan`；
/// 2. 显式 CLI 参数（`--model` / `--provider` / `--effort` / `--mode` / `--full-auto` / `--yolo`）；
/// 3. 历史会话活跃分支状态（若传入 `fork_entry`，按目标分叉点分支元数据推导）；
///    受 `[resume]` 配置开关控制（`restore_bypass_modes == false` 时将 Bypass 模式降级为 `Standard` 并告警）；
/// 4. 项目/全局默认配置 → 模型内置默认值（兼容历史旧版会话日志中为 `None` 的字段）。
pub fn resolve_resumed_session_settings(
    session_id: SessionId,
    entries: Vec<SessionEntry>,
    fork_entry: Option<EntryId>,
    resume_cfg: &ResumeConfig,
    overrides: ResumeCliOverrides,
) -> Result<ResumedSessionSettings, AppError> {
    let state = SessionState::from_entries(session_id, entries)?;
    resolve_resumed_session_settings_from_state(&state, fork_entry, resume_cfg, overrides)
}

/// Apply host restrictions after resolving saved preferences and explicit overrides.
pub fn constrain_mode(
    saved: PolicyMode,
    read_only: bool,
    sandbox_locked: bool,
    reviewer: &str,
    warnings: &mut Vec<String>,
) -> PolicyMode {
    crate::settings::PolicyConstraints {
        read_only,
        sandbox_lock: sandbox_locked.then_some(true),
        approver: reviewer,
    }
    .restored_mode(saved, "resumed session", warnings)
}
pub fn compatible_thinking(desired: ThinkingConfig, supported: bool) -> ThinkingConfig {
    if supported || !desired.is_enabled() {
        desired
    } else {
        ThinkingConfig::disabled()
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::collections::{BTreeMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use medal_core::{SessionWriteGuard, SessionWriteLock, StoreError};
    use medal_protocol::{
        ContentBlock, EntryPayload, PolicyMode, ReasoningEffort, SessionMeta, ThinkingConfig,
    };

    use super::*;
    use crate::sessions::{export, history};

    #[test]
    fn resumed_yolo_remembers_the_sandbox_and_respects_launch_constraints() {
        let mut constraints = crate::settings::PolicyConstraints {
            read_only: false,
            sandbox_lock: None,
            approver: "human",
        };
        let mut warnings = Vec::new();
        for sandbox in [false, true] {
            let policy = ResumePolicy::plan(
                Some(PolicyMode::Yolo),
                PolicyMode::Standard,
                sandbox,
                constraints,
                &mut warnings,
            );
            assert_eq!(policy.mode, PolicyMode::Yolo);
            assert!(!policy.sandbox_enabled);
            assert_eq!(policy.sandbox_before_yolo, Some(sandbox));
        }
        constraints.sandbox_lock = Some(true);
        let locked = ResumePolicy::plan(None, PolicyMode::Yolo, false, constraints, &mut warnings);
        assert_eq!(locked.mode, PolicyMode::Standard);
        assert!(locked.sandbox_enabled);
        assert_eq!(locked.sandbox_before_yolo, None);
        assert_eq!(warnings.len(), 1);
        constraints.read_only = true;
        let read_only =
            ResumePolicy::plan(None, PolicyMode::AutoEdit, true, constraints, &mut warnings);
        assert_eq!(read_only.mode, PolicyMode::Plan);
    }

    #[derive(Debug)]
    struct TestGuard {
        sid: SessionId,
        locks: Arc<Mutex<HashSet<SessionId>>>,
    }

    impl Drop for TestGuard {
        fn drop(&mut self) {
            self.locks.lock().unwrap().remove(&self.sid);
        }
    }

    impl SessionWriteGuard for TestGuard {
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    struct CountingMemoryStore {
        entries: Mutex<BTreeMap<SessionId, Vec<SessionEntry>>>,
        locks: Arc<Mutex<HashSet<SessionId>>>,
        load_calls: AtomicUsize,
    }

    impl CountingMemoryStore {
        fn new() -> Self {
            Self {
                entries: Mutex::new(BTreeMap::new()),
                locks: Arc::new(Mutex::new(HashSet::new())),
                load_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl SessionStore for CountingMemoryStore {
        async fn acquire_write_lock(
            &self,
            session_id: &SessionId,
        ) -> Result<SessionWriteLock, StoreError> {
            let sid = *session_id;
            let mut active = self.locks.lock().unwrap();
            if !active.insert(sid) {
                return Err(StoreError::SessionBusy { session_id: sid });
            }
            drop(active);
            Ok(SessionWriteLock::new(
                sid,
                Box::new(TestGuard {
                    sid,
                    locks: Arc::clone(&self.locks),
                }),
            ))
        }

        async fn append_locked(
            &self,
            lock: &SessionWriteLock,
            entry: &SessionEntry,
        ) -> Result<(), StoreError> {
            self.entries
                .lock()
                .unwrap()
                .entry(lock.session_id())
                .or_default()
                .push(entry.clone());
            Ok(())
        }

        async fn append(
            &self,
            session_id: &SessionId,
            entry: &SessionEntry,
        ) -> Result<(), StoreError> {
            if self.locks.lock().unwrap().contains(session_id) {
                return Err(StoreError::SessionBusy {
                    session_id: *session_id,
                });
            }
            self.entries
                .lock()
                .unwrap()
                .entry(*session_id)
                .or_default()
                .push(entry.clone());
            Ok(())
        }

        async fn load_entries(
            &self,
            session_id: &SessionId,
        ) -> Result<Vec<SessionEntry>, StoreError> {
            self.load_calls.fetch_add(1, Ordering::SeqCst);
            self.entries
                .lock()
                .unwrap()
                .get(session_id)
                .cloned()
                .ok_or(StoreError::SessionNotFound(*session_id))
        }

        async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
            let guard = self.entries.lock().unwrap();
            Ok(guard
                .iter()
                .filter_map(|(sid, entries)| medal_protocol::build_session_meta(*sid, entries))
                .collect())
        }

        async fn delete_session(&self, session_id: &SessionId) -> Result<(), StoreError> {
            let _lock = self.acquire_write_lock(session_id).await?;
            self.entries
                .lock()
                .unwrap()
                .remove(session_id)
                .map(|_| ())
                .ok_or(StoreError::SessionNotFound(*session_id))
        }
    }

    #[test]
    fn prepare_resume_reads_once_with_fork_and_history_ops_respect_lock() {
        let store = CountingMemoryStore::new();
        let sid = SessionId::new();
        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/repo".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::High)),
                policy_mode: Some(PolicyMode::AutoEdit),
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("hello")],
            },
        );
        let m2 = SessionEntry::new(
            Some(u1.id),
            300,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        store
            .entries
            .lock()
            .unwrap()
            .insert(sid, vec![root, u1.clone(), m2]);

        // UUIDv7 在同一毫秒内共享时间戳前缀，取足以唯一区分的非完整前缀。
        let u1_str = u1.id.to_string();
        let fork_prefix = u1_str[..u1_str.len() - 4].to_owned();
        let prepared = futures_block_on(prepare_resume_session(
            &store,
            sid,
            Some(&fork_prefix),
            &ResumeConfig::default(),
            ResumeCliOverrides::default(),
        ))
        .unwrap();

        // 仅加载一次日志就完成了写锁获取、前缀分叉解析和目标分支设置计算
        assert_eq!(store.load_calls.load(Ordering::SeqCst), 1);
        assert_eq!(prepared.fork_entry, Some(u1.id));
        assert_eq!(
            prepared.settings.model.as_deref(),
            Some("claude-sonnet-5-6")
        );
        assert_eq!(prepared.settings.provider.as_deref(), Some("anthropic"));
        assert_eq!(prepared.settings.policy_mode, Some(PolicyMode::AutoEdit));

        // 持有 PreparedResume 期间，外部历史 rename/delete 必须报 SessionBusy，但只读导出允许通过
        assert!(matches!(
            futures_block_on(history::rename_persisted_session(&store, sid, "outside")),
            Err(AppError::Store(StoreError::SessionBusy { session_id })) if session_id == sid
        ));
        assert!(matches!(
            futures_block_on(history::delete_persisted_session(&store, sid)),
            Err(AppError::Store(StoreError::SessionBusy { session_id })) if session_id == sid
        ));
        let exported =
            futures_block_on(export::export_persisted_session(&store, sid, false)).unwrap();
        assert!(exported.content.contains("hello"));

        // 释放 PreparedResume 后，外部历史 rename 与 delete 均可正常执行
        drop(prepared);
        let title = futures_block_on(history::rename_persisted_session(
            &store,
            sid,
            "  new title  ",
        ))
        .unwrap();
        assert_eq!(title, "new title");
        futures_block_on(history::delete_persisted_session(&store, sid)).unwrap();
    }

    fn futures_block_on<F: std::future::Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut fut = std::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("in-memory future unexpectedly returned Pending"),
        }
    }
}
