//! 依赖倒置核心端口（Port Traits），定义 `medal-core` 与全部外部世界的边界契约。
//!
//! # 设计要点
//! - 所有外设 crate（`medal-provider`、`medal-store`、`medal-sandbox`、`medal-tools`、
//!   未来的 `medal-mcp`）只向内依赖本模块的 Trait，彼此之间**零横向依赖**；
//! - Rust 1.95 中原生 `async fn` in Trait 仍不满足 `dyn` 对象安全，而插件化 Harness 需要在
//!   集合中存放异构 `Arc<dyn Tool>` / `Arc<dyn Hook>` / `Arc<dyn ModelProvider>`。因此这里采用
//!   `#[async_trait]` 与 [`BoxStream`]——在网络/磁盘/子进程等 I/O 边界，单次 Future 装箱开销
//!   可忽略不计，却换来极清爽的插件扩展体验。

mod model;
mod tool;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::Stream;
pub use medal_protocol::{
    CacheTtl, ReasoningEffort, ThinkingConfig, ThinkingDisplay, ThinkingMode,
};
use medal_protocol::{
    Message, SessionEntry, SessionId, SessionMeta, StopReason, TokenUsage, ToolCallId, ToolSpec,
    TurnId,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, SandboxError, StoreError};

pub use model::{ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities};
pub use tool::{
    ProgressSender, SandboxRetryProposal, Tool, ToolContext, ToolOutput, ToolProvider,
    UserQuestionBroker, UserQuestionHandle,
};

/// 跨异步 Port Trait 使用的 dyn-compatible 堆装箱流类型别名。
pub type BoxStream<'a, T> = Pin<Box<dyn Stream<Item = T> + Send + 'a>>;

// =============================================================================
// 3. 会话持久化端口（SessionStore）
// =============================================================================

/// 单个持久化会话的独占写入锁底层守卫（RAII，Drop 时释放进程内与跨进程锁）。
pub trait SessionWriteGuard: Send + Sync + std::fmt::Debug + 'static {
    /// 向下转型供具体 [`SessionStore`] 实现验证锁句柄归属。
    fn as_any(&self) -> &dyn std::any::Any;
}

/// 封装单个会话独占写入租约的 RAII 句柄。
///
/// 同一持久化会话任意时刻只允许一个活跃写入方持有此锁；只读查看与导出不受影响。
/// 当持有方退出、关闭或崩溃时，底层守卫自动释放锁。
#[derive(Debug)]
pub struct SessionWriteLock {
    session_id: SessionId,
    guard: Option<Box<dyn SessionWriteGuard>>,
}

impl SessionWriteLock {
    /// 使用具体存储后端提供的守卫构造 [`SessionWriteLock`]。
    pub fn new(session_id: SessionId, guard: Box<dyn SessionWriteGuard>) -> Self {
        Self {
            session_id,
            guard: Some(guard),
        }
    }

    /// 构造无锁占位句柄（供未实现跨进程锁的测试或虚拟 [`SessionStore`] 默认使用）。
    pub const fn noop(session_id: SessionId) -> Self {
        Self {
            session_id,
            guard: None,
        }
    }

    /// 返回该写入租约绑定的会话 ID。
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 向下转型为存储后端自定义的底层守卫类型，用于校验写入租约有效性。
    pub fn downcast_guard<T: 'static>(&self) -> Option<&T> {
        self.guard
            .as_deref()
            .and_then(|g| g.as_any().downcast_ref::<T>())
    }
}

/// 只追加事件溯源会话存储端口（如 `JsonlSessionStore` / `MemorySessionStore`）。
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// 获取目标会话的独占写入租约（非阻塞）；若已被其他活跃进程或会话占用则返回 [`StoreError::SessionBusy`]。
    async fn acquire_write_lock(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionWriteLock, StoreError> {
        Ok(SessionWriteLock::noop(*session_id))
    }

    /// 在调用方已持有 [`SessionWriteLock`] 的前提下，向目标会话日志尾部追加一条不可变事件节点。
    async fn append_locked(
        &self,
        lock: &SessionWriteLock,
        entry: &SessionEntry,
    ) -> Result<(), StoreError> {
        self.append(&lock.session_id(), entry).await
    }

    /// 以持久化方式向目标会话日志尾部追加一条不可变事件节点。
    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError>;

    /// 按日志顺序加载指定会话的全部历史事件节点，供 [`crate::SessionState::from_entries`] 重建。
    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError>;

    /// 列举存储中全部已知会话的摘要信息。
    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError>;

    /// 返回与显示形式的 ID 前缀匹配的可列举会话，忽略 ASCII 大小写，不保证顺序。
    async fn session_ids_by_prefix(&self, prefix: &str) -> Result<Vec<SessionId>, StoreError> {
        Ok(self
            .list_sessions()
            .await?
            .into_iter()
            .map(|m| m.id)
            .filter(|id| id.matches_prefix(prefix))
            .collect())
    }

    /// 删除指定持久化会话（须在无活跃写入方占用时执行，否则返回 [`StoreError::SessionBusy`]）。
    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StoreError> {
        Err(StoreError::Io {
            message: format!("session deletion is not supported for '{session_id}'"),
        })
    }
}

// =============================================================================
// 4. 安全沙箱端口（ExecutionSandbox）
// =============================================================================

/// 路径边界检查时的访问模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathAccess {
    /// 只读访问。
    Read,
    /// 创建、修改或删除。
    Write,
}

/// 单次命令的细粒度沙箱权限覆盖（保持子进程留在 OS 沙箱内，避免非黑即白的整条命令脱沙箱）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandSandboxOverrides {
    /// 仅针对本次命令额外允许写入的宿主机目录（只读工作区模式下禁止）。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 仅针对本次命令从默认敏感拒读清单豁免的只读路径。
    pub allow_read_paths: Vec<PathBuf>,
    /// 仅针对本次命令允许连接的宿主机 Unix Domain Socket（只读工作区模式下禁止）。
    pub allow_unix_sockets: Vec<PathBuf>,
    /// 仅针对本次命令允许写入 `.git` 元数据（仍强制锁定 `.git/hooks`/`config`/`info`；只读工作区模式下禁止）。
    pub allow_git_write: bool,
    /// 受控域名白名单代理绑定的本机回环端口（由 `DomainProxySandbox` 自动注入）：
    /// - macOS Seatbelt 仅放行指向该精确单端口的 `(remote ip "localhost:<port>")`，不再开放整个 `localhost:*`；
    /// - Linux `BubblewrapSandbox` 在 `--unshare-net` 隔离网络命名空间内通过 UDS 隧道桥接到该端口。
    pub local_proxy_port: Option<u16>,
}

impl CommandSandboxOverrides {
    /// 是否包含任何请求放宽的单次沙箱边界（不含内部注入的 `local_proxy_port`）。
    pub fn has_user_overrides(&self) -> bool {
        self.allow_git_write
            || !self.extra_writable_paths.is_empty()
            || !self.allow_read_paths.is_empty()
            || !self.allow_unix_sockets.is_empty()
    }
}

/// 交给 [`ExecutionSandbox::exec`] 在受限环境中启动子进程的声明式规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// 待执行程序或 Shell 路径。
    pub program: String,
    /// 显式参数列表（避免不必要的二次 Shell 拼接注入）。
    pub args: Vec<String>,
    /// 工作目录（须位于 Workspace 边界内）。
    pub cwd: PathBuf,
    /// 注入子进程的额外环境变量（使用 `BTreeMap` 保持确定性）。
    pub env: BTreeMap<String, String>,
    /// 最大运行墙钟时间，超时后强杀整个进程组。
    pub timeout: Duration,
    /// 当 OS 沙箱支持网络隔离时，是否允许出站网络访问。
    pub allow_network: bool,
    /// 是否经人工审批后针对本条命令临时绕过 OS 沙箱执行（仍保留工作区 `cwd` 校验、超时强杀与核心 LLM 密钥脱敏）。
    pub bypass_sandbox: bool,
    /// 针对本条命令的细粒度沙箱边界扩展与受控本地代理端口。
    pub sandbox_overrides: CommandSandboxOverrides,
}

/// 沙箱内子进程执行完毕后捕获的输出结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// 进程退出码（若被信号终止则为 `None`）。
    pub exit_code: Option<i32>,
    /// 捕获的标准输出（按 UTF-8 宽容解码）。
    pub stdout: String,
    /// 捕获的标准错误（按 UTF-8 宽容解码）。
    pub stderr: String,
    /// 是否因超时而被强制终止。
    pub timed_out: bool,
}

/// 沙箱子进程可选交互 I/O 控制（支持预置标准输入与伪终端 PTY 非缓冲流式输出）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessIoOptions {
    /// 可选写入子进程 `stdin` 后自动关闭（EOF）的字节载荷（供 `patch`/`jq`/`python -` 等工具使用）。
    pub stdin: Option<Vec<u8>>,
    /// 是否通过伪终端（PTY）包装子进程，消除长编译/测试任务的全缓冲输出延迟。
    pub use_pty: bool,
}

/// 抽象工作区路径防逃逸与 OS 级进程沙箱（如 macOS Seatbelt / Linux Landlock）的核心端口。
#[async_trait]
pub trait ExecutionSandbox: Send + Sync {
    /// 当前沙箱实例是否启用了真实的操作系统级进程隔离（如 macOS Seatbelt / Linux `bwrap`）。
    ///
    /// 默认返回 `false`（如 `NoopSandbox`）；真实 OS 沙箱适配器应覆盖为 `true`，供工具在命令
    /// 失败时附带精准的沙箱拦截诊断提示。
    fn is_os_sandboxed(&self) -> bool {
        false
    }

    /// Public sandbox boundaries used for delegated review. Never include credentials.
    fn review_permissions(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    /// 规范化解析 `path` 并校验其未通过 `..` 或符号链接逃逸出 Workspace 边界。
    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError>;

    /// 以只读方式安全打开工作区边界内的普通文件，并返回规范路径与文件句柄。
    ///
    /// 默认实现先执行 [`ExecutionSandbox::validate_path`] 再打开文件；支持目录 FD 能力的
    /// 具体沙箱实现应覆盖此方法，使用 `openat` + `O_NOFOLLOW` 消除符号链接 TOCTOU 竞争窗口。
    fn open_file_read(&self, path: &Path) -> Result<(PathBuf, std::fs::File), SandboxError> {
        let safe = self.validate_path(path, PathAccess::Read)?;
        let file = std::fs::File::open(&safe).map_err(|err| SandboxError::ExecutionFailed {
            message: format!("failed to open '{}' for reading: {err}", safe.display()),
        })?;
        Ok((safe, file))
    }

    /// 以原子替换方式向工作区边界内写入文件内容（支持自动创建缺失的父目录），返回规范路径。
    ///
    /// 具体沙箱实现应覆盖此方法，通过父目录 FD + `openat`/`O_NOFOLLOW` 消除符号链接 TOCTOU。
    fn write_file_atomic(&self, path: &Path, data: &[u8]) -> Result<PathBuf, SandboxError> {
        let safe = self.validate_path(path, PathAccess::Write)?;
        if let Some(parent) = safe.parent() {
            std::fs::create_dir_all(parent).map_err(|err| SandboxError::ExecutionFailed {
                message: format!(
                    "failed to create parent directory '{}': {err}",
                    parent.display()
                ),
            })?;
        }
        std::fs::write(&safe, data).map_err(|err| SandboxError::ExecutionFailed {
            message: format!("failed to write '{}': {err}", safe.display()),
        })?;
        Ok(safe)
    }

    /// 在沙箱边界内执行子进程，并在 `cancel` 触发或超时时清理整个子进程树（杜绝僵尸进程）。
    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError>;

    /// 在沙箱边界内以实时增量流式捕获模式执行子进程（供后台任务管理器持续读取输出）。
    ///
    /// `on_chunk(is_stderr, text)` 会在收到新字节片段时触发；默认实现回退至 [`ExecutionSandbox::exec`]。
    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let out = self.exec(spec, cancel).await?;
        if !out.stdout.is_empty() {
            on_chunk(false, &out.stdout);
        }
        if !out.stderr.is_empty() {
            on_chunk(true, &out.stderr);
        }
        Ok(out)
    }

    /// 在沙箱边界内以可选 `stdin` 注入或 PTY 模式执行子进程（默认实现回退至 [`Self::exec_streaming`]）。
    async fn exec_with_io(
        &self,
        spec: CommandSpec,
        io: ProcessIoOptions,
        cancel: CancellationToken,
        on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
    ) -> Result<CommandOutput, SandboxError> {
        let _ = io;
        match on_chunk {
            Some(cb) => self.exec_streaming(spec, cancel, cb).await,
            None => self.exec(spec, cancel).await,
        }
    }
}

// =============================================================================
// 5. 生命周期钩子端口（Hook）
// =============================================================================

/// Turn 级或模型调用级钩子返回的拦截动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnHookAction {
    /// 正常放行。
    Continue,
    /// 阻断当前操作并附带原因。
    Block {
        /// 写入事件流与日志的阻断说明。
        reason: String,
    },
}

/// [`Hook::before_tool`] 返回的前置工具拦截动作。
#[derive(Debug, Clone, PartialEq)]
pub enum ToolHookAction {
    /// 保持原参数继续执行。
    Continue,
    /// 在执行前改写工具 JSON 入参（例如注入默认选项或脱敏）。
    ModifyInput(Value),
    /// 提前拦截工具调用，并将 `reason` 作为可恢复错误反馈给模型。
    Block {
        /// 返回给模型的拦截说明。
        reason: String,
    },
}

/// [`Hook::after_tool`] 返回的后置工具拦截动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostToolHookAction {
    /// 保持原始工具输出不变。
    Continue,
    /// 在写入会话日志前改写或脱敏 [`ToolOutput`]（例如擦除密钥/Token 泄露）。
    ModifyOutput(ToolOutput),
}

/// 传递给工具前置/后置钩子的只读调用上下文。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolHookContext {
    /// 所属会话 ID。
    pub session_id: SessionId,
    /// 所属 Turn ID。
    pub turn_id: TurnId,
    /// 工具调用 ID。
    pub call_id: ToolCallId,
    /// 目标工具规格。
    pub spec: ToolSpec,
    /// 当前工具 JSON 参数。
    pub input: Value,
}

/// 可扩展生命周期切面端口，用于审计日志、指标埋点、敏感信息脱敏与自定义护栏。
///
/// 所有钩子方法均提供默认空操作实现，调用方只需覆盖自己关心的切面。
#[async_trait]
pub trait Hook: Send + Sync {
    /// 钩子唯一标识名（用于报错定位与 Tracing Span 标注）。
    fn name(&self) -> &str;

    /// Turn 启动前触发。
    async fn before_turn(
        &self,
        _session_id: SessionId,
        _turn_id: TurnId,
    ) -> Result<TurnHookAction, CoreError> {
        Ok(TurnHookAction::Continue)
    }

    /// 每次向 [`ModelProvider`] 发送投影后的 [`ModelRequest`] 前触发。
    async fn before_model(
        &self,
        _session_id: SessionId,
        _turn_id: TurnId,
        _request: &ModelRequest,
    ) -> Result<TurnHookAction, CoreError> {
        Ok(TurnHookAction::Continue)
    }

    /// 工具进入策略审批与执行前触发，可审计、改写参数或直接阻断。
    async fn before_tool(&self, _ctx: &ToolHookContext) -> Result<ToolHookAction, CoreError> {
        Ok(ToolHookAction::Continue)
    }

    /// 工具执行后、输出截断落盘前触发，可审计或对输出做敏感信息脱敏。
    async fn after_tool(
        &self,
        _ctx: &ToolHookContext,
        _output: &ToolOutput,
    ) -> Result<PostToolHookAction, CoreError> {
        Ok(PostToolHookAction::Continue)
    }

    /// Turn 结束时触发（无论正常结束、取消或出错）。
    async fn after_turn(
        &self,
        _session_id: SessionId,
        _turn_id: TurnId,
        _usage: TokenUsage,
        _stop_reason: StopReason,
    ) -> Result<(), CoreError> {
        Ok(())
    }
}

// =============================================================================
// 6. 上下文压缩策略端口（CompactionStrategy）
// =============================================================================

/// 供 Cache-Warm 压缩复用的热缓存前缀快照（与主对话请求共享 `system_prompt`、`tools`、`thinking` 与缓存键）。
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionCachePrefix {
    /// 与主请求完全一致的系统提示词。
    pub system_prompt: String,
    /// 与主请求完全一致的工具规格列表（维持字典序字节稳定以命中前缀缓存）。
    pub tools: Vec<ToolSpec>,
    /// 截至本次压缩覆盖边界、已在前序步骤写入厂商 Prompt Cache 的投影消息前缀。
    pub messages: Vec<Message>,
    /// 与主请求保持一致的思考/推理配置，防止开启思考时热前缀无法命中缓存。
    pub thinking: ThinkingConfig,
    /// 期望复用的 Prompt Cache TTL。
    pub cache_ttl: CacheTtl,
    /// 期望复用的 Prompt Cache 路由键。
    pub cache_key: Option<String>,
}

/// 传递给 [`CompactionStrategy::compact`] 的压缩请求上下文。
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionRequest {
    /// 所属会话 ID。
    pub session_id: SessionId,
    /// 当前会话使用的模型标识。
    pub model: String,
    /// 活跃分支上需要浓缩的历史事件条目（按时间正序）。
    pub entries: Vec<SessionEntry>,
    /// 可选的用户压缩偏好指令。
    pub instructions: Option<String>,
    /// 期望压缩后摘要控制的目标 Token 上限。
    pub target_max_tokens: u64,
    /// 可选热缓存前缀；提供后 `ModelCompactor` 将优先复用 Prompt Cache 发起 Fork 压缩。
    pub cached_prefix: Option<CompactionCachePrefix>,
}

/// [`CompactionStrategy::compact`] 生成的压缩产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionResult {
    /// 将被写入只追加 `CompactionCheckpoint` 的浓缩摘要文本。
    pub summary: String,
    /// 摘要自身的估算 Token 数。
    pub estimated_tokens: u64,
    /// 生成本次压缩摘要消耗的真实模型 Token 用量（确定性压缩为全零）。
    pub usage: TokenUsage,
}

/// 可插拔上下文压缩策略端口（例如调用 LLM 生成结构化摘要，或测试用的确定性规则摘要）。
#[async_trait]
pub trait CompactionStrategy: Send + Sync {
    /// 将指定历史条目浓缩为一段结构化摘要文本。
    async fn compact(
        &self,
        request: CompactionRequest,
        cancel: CancellationToken,
    ) -> Result<CompactionResult, CoreError>;
}
