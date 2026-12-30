//! 依赖倒置核心端口（Port Traits），定义 `medal-core` 与全部外部世界的边界契约。
//!
//! # 设计要点
//! - 所有外设 crate（`medal-provider`、`medal-store`、`medal-sandbox`、`medal-tools`、
//!   未来的 `medal-mcp`）只向内依赖本模块的 Trait，彼此之间**零横向依赖**；
//! - Rust 1.95 中原生 `async fn` in Trait 仍不满足 `dyn` 对象安全，而插件化 Harness 需要在
//!   集合中存放异构 `Arc<dyn Tool>` / `Arc<dyn Hook>` / `Arc<dyn ModelProvider>`。因此这里采用
//!   `#[async_trait]` 与 [`BoxStream`]——在网络/磁盘/子进程等 I/O 边界，单次 Future 装箱开销
//!   可忽略不计，却换来极清爽的插件扩展体验。

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::Stream;
use medal_protocol::{
    AgentEvent, ConcurrencySafety, Message, SessionEntry, SessionId, SessionMeta, StopReason,
    TodoItem, TokenUsage, ToolCallId, ToolOutputBlock, ToolSpec, TurnId, UserQuestionRequest,
    UserQuestionResponse,
};
pub use medal_protocol::{
    CacheTtl, ReasoningEffort, ThinkingConfig, ThinkingDisplay, ThinkingMode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, ProviderError, SandboxError, StoreError, ToolError};

/// 跨异步 Port Trait 使用的 dyn-compatible 堆装箱流类型别名。
pub type BoxStream<'a, T> = Pin<Box<dyn Stream<Item = T> + Send + 'a>>;

// =============================================================================
// 1. 模型接入端口（ModelProvider）
// =============================================================================

/// [`ModelProvider`] 声明的静态能力画像，用于上下文预算与请求特性协商。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    /// 模型最大上下文窗口（Token）。
    pub context_window: u64,
    /// 单步最大输出 Token 上限。
    pub max_output_tokens: u64,
    /// 是否原生支持扩展推理 / Thinking 内容块。
    pub supports_thinking: bool,
    /// 是否支持显式或自动 Prompt Caching。
    pub supports_prompt_cache: bool,
    /// 是否支持结构化工具调用（Function / Tool Calling）。
    pub supports_tool_use: bool,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            context_window: 200_000,
            max_output_tokens: 8_192,
            supports_thinking: true,
            supports_prompt_cache: true,
            supports_tool_use: true,
        }
    }
}

impl ProviderCapabilities {
    /// Anthropic Claude 5.6（`claude-opus-5-6` / `claude-sonnet-5-6`）能力预设：1M 上下文、128K 输出。
    pub const fn claude_5_6() -> Self {
        Self {
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            supports_prompt_cache: true,
            supports_tool_use: true,
        }
    }

    /// OpenAI GPT-6.3 Astra（`gpt-6.3-astra`）能力预设：1.05M 上下文、128K 输出。
    pub const fn gpt_6_3_astra() -> Self {
        Self {
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            supports_prompt_cache: true,
            supports_tool_use: true,
        }
    }

    /// DeepSeek V4.1 Flash（`deepseek-flash` / `DeepSeek-V4.1-Flash-1214`）能力预设：1M 上下文、64K 输出。
    pub const fn deepseek_v4_1_flash() -> Self {
        Self {
            context_window: 1_000_000,
            max_output_tokens: 65_536,
            supports_thinking: true,
            supports_prompt_cache: true,
            supports_tool_use: true,
        }
    }
}

/// 传给 [`ModelProvider::stream`] 的标准化推理请求（由 `ContextProjector` 生成）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRequest {
    /// 目标模型名称（例如 `claude-sonnet-5-6`、`gpt-6.3-astra`、`deepseek-flash`）。
    pub model: String,
    /// 保持字节级稳定的系统提示词，用于最大化命中 Prompt Cache。
    pub system_prompt: String,
    /// 从最新压缩检查点向后投影出的标准对话消息列表。
    pub messages: Vec<Message>,
    /// 按确定性字典序排列的工具规格列表（来自 `BTreeMap` 注册表）。
    pub tools: Vec<ToolSpec>,
    /// 本推理步允许生成的最大输出 Token 数。
    pub max_tokens: u32,
    /// 可选采样温度（注意：现代推理模型与 Anthropic `2026-10-21` 协议可能要求省略）。
    pub temperature: Option<f32>,
    /// 思考/推理配置。
    pub thinking: ThinkingConfig,
    /// 是否在支持的厂商协议中注入 Prompt Cache 断点标记或路由 hints。
    pub enable_prompt_cache: bool,
    /// 期望的 Prompt Cache 保留时长档位。
    pub cache_ttl: CacheTtl,
    /// 可选缓存路由键（例如基于 `session_id` 派生，用于提升 OpenAI Responses / Chat 命中率）。
    pub cache_key: Option<String>,
}

/// [`ModelProvider::stream`] 发射的标准化流式增量事件。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelStreamEvent {
    /// 助手正文增量文本片段。
    TextDelta(String),
    /// 推理思考增量文本片段。
    ThinkingDelta(String),
    /// 厂商下发的思考加密签名（如 Anthropic `signature_delta`）。
    ThinkingSignature(String),
    /// 厂商返回了脱敏隐藏的思考块。
    RedactedThinking,
    /// 模型开始输出一个新的工具调用。
    ToolCallStart {
        /// 厂商分配的工具调用 ID。
        id: ToolCallId,
        /// 目标工具名。
        name: String,
    },
    /// 进行中工具调用的增量 JSON 参数片段。
    ToolCallArgsDelta {
        /// 工具调用 ID。
        id: ToolCallId,
        /// 原始 JSON 增量碎片。
        delta: String,
    },
    /// 进行中工具调用参数流传输结束。
    ToolCallEnd {
        /// 工具调用 ID。
        id: ToolCallId,
    },
    /// 厂商上报的 Token 消耗统计（可能分片到达并在运行时累加）。
    Usage(TokenUsage),
    /// 模型本步生成完毕并携带归一化停止原因。
    Done {
        /// 停止原因。
        stop_reason: StopReason,
    },
}

/// 屏蔽不同 LLM 厂商 HTTP/SSE 差异的统一模型接入端口。
#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// 返回当前 Provider / 模型的静态能力描述。
    fn capabilities(&self) -> ProviderCapabilities;

    /// 发起一次流式模型推理请求。
    ///
    /// # 取消安全契约
    /// 当调用方 `Drop` 返回的流时，具体适配器必须同步取消底层在途 HTTP 连接。
    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>;
}

// =============================================================================
// 2. 工具与动态工具源端口（Tool & ToolProvider）
// =============================================================================

/// 注入到 [`ToolContext`] 中的非阻塞进度回报句柄。
///
/// 设计意图：底层使用**有界通道 + `try_send`**，即使工具高频刷日志或前端暂时消费慢，
/// 也绝不会反向阻塞工具主逻辑或引发死锁。
#[derive(Clone, Default)]
pub struct ProgressSender {
    tx: Option<mpsc::Sender<String>>,
}

impl ProgressSender {
    /// 创建空操作进度发送器（适用于单测或无需进度展示的场景）。
    pub const fn noop() -> Self {
        Self { tx: None }
    }

    /// 包装一个有界 Tokio `mpsc::Sender`。
    pub const fn new(tx: mpsc::Sender<String>) -> Self {
        Self { tx: Some(tx) }
    }

    /// 尽力发送一条进度提示，通道满时静默丢弃而非阻塞等待。
    pub fn emit(&self, message: impl Into<String>) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(message.into());
        }
    }
}

impl fmt::Debug for ProgressSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProgressSender")
            .field("connected", &self.tx.is_some())
            .finish()
    }
}

/// 无死锁交互式用户提问协调器：关联等待人类回答的 `ask_user` 调用 ID 与唤醒用 `oneshot`。
#[derive(Clone, Default)]
pub struct UserQuestionBroker {
    pending:
        Arc<Mutex<std::collections::HashMap<ToolCallId, oneshot::Sender<UserQuestionResponse>>>>,
}

impl fmt::Debug for UserQuestionBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserQuestionBroker").finish_non_exhaustive()
    }
}

impl UserQuestionBroker {
    /// 创建一个空的提问协调器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 为指定 `call_id` 注册回复通道并返回接收端（必须在发射 `UserQuestionRequested` 前调用）。
    pub async fn register(&self, call_id: ToolCallId) -> oneshot::Receiver<UserQuestionResponse> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(call_id, tx);
        rx
    }

    /// 投递用户的提问答复；若对应工具仍在等待且投递成功返回 `true`。
    pub async fn resolve(&self, call_id: &ToolCallId, response: UserQuestionResponse) -> bool {
        let sender = self.pending.lock().await.remove(call_id);
        match sender {
            Some(tx) => tx.send(response).is_ok(),
            None => false,
        }
    }

    /// 移除指定等待条目（用于取消或发送失败后的资源清理）。
    pub async fn remove(&self, call_id: &ToolCallId) {
        self.pending.lock().await.remove(call_id);
    }

    /// 取消全部等待中的用户提问请求，使挂起中的 `ask_user` 工具立即感知中断。
    pub async fn cancel_all(&self) {
        self.pending.lock().await.clear();
    }
}

/// 注入到 [`ToolContext`] 中的单次调用用户提问句柄（仅交互式主会话启用，无头与子代理为 `None`）。
#[derive(Clone)]
pub struct UserQuestionHandle {
    broker: UserQuestionBroker,
    event_tx: mpsc::Sender<AgentEvent>,
    turn_id: TurnId,
    call_id: ToolCallId,
}

impl fmt::Debug for UserQuestionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserQuestionHandle")
            .field("turn_id", &self.turn_id)
            .field("call_id", &self.call_id)
            .finish_non_exhaustive()
    }
}

impl UserQuestionHandle {
    /// 构造绑定到指定调用上下文的提问句柄。
    pub const fn new(
        broker: UserQuestionBroker,
        event_tx: mpsc::Sender<AgentEvent>,
        turn_id: TurnId,
        call_id: ToolCallId,
    ) -> Self {
        Self {
            broker,
            event_tx,
            turn_id,
            call_id,
        }
    }

    /// 发射 [`AgentEvent::UserQuestionRequested`] 并挂起等待用户答复，严格响应 `cancel`。
    pub async fn ask(
        &self,
        request: UserQuestionRequest,
        cancel: &CancellationToken,
    ) -> Result<UserQuestionResponse, ToolError> {
        let rx = self.broker.register(self.call_id.clone()).await;
        if self
            .event_tx
            .send(AgentEvent::UserQuestionRequested {
                turn_id: self.turn_id,
                call_id: self.call_id.clone(),
                request,
            })
            .await
            .is_err()
        {
            self.broker.remove(&self.call_id).await;
            return Err(ToolError::Cancelled);
        }

        tokio::select! {
            () = cancel.cancelled() => {
                self.broker.remove(&self.call_id).await;
                Err(ToolError::Cancelled)
            }
            res = rx => res.map_err(|_| ToolError::Cancelled),
        }
    }
}

/// 每次调用 [`Tool::execute`] 时显式注入的执行上下文。
///
/// 设计意图：**零全局变量 / 零隐式单例**。工作区路径、沙箱实现、取消令牌、进度通道全部
/// 通过参数显式传递，使每一个工具都天然并发安全、可隔离、易单测。
#[derive(Clone)]
pub struct ToolContext {
    /// 所属会话 ID。
    pub session_id: SessionId,
    /// 所属 Turn ID。
    pub turn_id: TurnId,
    /// 当前工具调用关联 ID。
    pub call_id: ToolCallId,
    /// 约束文件与命令执行的规范化 Workspace 根目录。
    pub workspace_root: PathBuf,
    /// 从组合根注入的 OS/路径沙箱实现。
    pub sandbox: Arc<dyn ExecutionSandbox>,
    /// 与当前 Turn 绑定的树形取消令牌（触发时级联终止工具与子代理）。
    pub cancel: CancellationToken,
    /// 面向长耗时工具的非阻塞进度上报通道。
    pub progress: ProgressSender,
    /// 面向交互式澄清工具（`ask_user`）的提问句柄（无头模式与子代理为 `None`）。
    pub user_question: Option<UserQuestionHandle>,
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("session_id", &self.session_id)
            .field("turn_id", &self.turn_id)
            .field("call_id", &self.call_id)
            .field("workspace_root", &self.workspace_root)
            .field("cancelled", &self.cancel.is_cancelled())
            .finish_non_exhaustive()
    }
}

/// [`Tool::execute`] 返回的结构化执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    /// 有序输出内容块列表。
    pub content: Vec<ToolOutputBlock>,
    /// 标记结果是否为模型可感知的错误。
    pub is_error: bool,
    /// 本次工具内部委派模型/子代理产生的额外 Token 消耗（由运行时汇总进父 Turn 与会话累计）。
    pub delegated_usage: TokenUsage,
    /// 可选会话级结构化任务清单更新（由运行时单写者落盘 `TodoListUpdated` 并广播事件）。
    pub todo_update: Option<Vec<TodoItem>>,
}

impl ToolOutput {
    /// 构造成功的纯文本工具输出。
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolOutputBlock::text(text)],
            is_error: false,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
        }
    }

    /// 构造包含任意多模态输出块（文本/图片/资源）的工具输出。
    pub fn blocks(content: Vec<ToolOutputBlock>) -> Self {
        Self {
            content,
            is_error: false,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
        }
    }

    /// 构造模型可自纠错的错误输出。
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ToolOutputBlock::text(message)],
            is_error: true,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
        }
    }

    /// 附加子代理或委托模型消耗的 Token 统计。
    #[must_use]
    pub const fn with_delegated_usage(mut self, usage: TokenUsage) -> Self {
        self.delegated_usage = usage;
        self
    }

    /// 附加结构化任务清单快照更新（由运行时单写者落盘并广播）。
    #[must_use]
    pub fn with_todo_update(mut self, items: Vec<TodoItem>) -> Self {
        self.todo_update = Some(items);
        self
    }

    /// 生成压缩为单行、且按 Unicode 字符数截断至 `max_chars` 的简洁预览（用于 `ToolFinished` 事件）。
    pub fn preview(&self, max_chars: usize) -> String {
        let mut out = String::new();
        let mut count = 0usize;
        let mut need_space = false;
        let mut truncated = false;

        let mut push_segment = |segment: &str| {
            for ch in segment.chars() {
                if ch.is_whitespace() {
                    if !out.is_empty() {
                        need_space = true;
                    }
                    continue;
                }
                if need_space {
                    if count >= max_chars {
                        truncated = true;
                        return false;
                    }
                    out.push(' ');
                    count += 1;
                    need_space = false;
                }
                if count >= max_chars {
                    truncated = true;
                    return false;
                }
                out.push(ch);
                count += 1;
            }
            if !out.is_empty() {
                need_space = true;
            }
            true
        };

        for block in &self.content {
            match block {
                ToolOutputBlock::Text { text } if !push_segment(text) => break,
                ToolOutputBlock::Image {
                    media_type,
                    source,
                    alt_text,
                } => {
                    let bytes = source.approx_byte_len();
                    let label = match alt_text {
                        Some(alt) if !alt.is_empty() => {
                            format!("[image: {alt} ({media_type}, {bytes}B)]")
                        }
                        _ => format!("[image: {media_type}, {bytes}B]"),
                    };
                    if !push_segment(&label) {
                        break;
                    }
                }
                ToolOutputBlock::Resource {
                    uri,
                    media_type,
                    title,
                    ..
                } => {
                    let label = format!(
                        "[resource: {} ({media_type})]",
                        title.as_deref().unwrap_or(uri.as_str())
                    );
                    if !push_segment(&label) {
                        break;
                    }
                }
                ToolOutputBlock::TruncatedNotice {
                    original_bytes,
                    kept_bytes,
                    ..
                } => {
                    // 使用 write! 构造紧凑摘要片段，达到 max_chars 后即停止继续扫描其余块
                    let mut notice = String::new();
                    let _ = write!(
                        notice,
                        "[truncated: kept {kept_bytes} of {original_bytes} bytes]"
                    );
                    if !push_segment(&notice) {
                        break;
                    }
                }
                _ => {}
            }
        }

        if truncated {
            out.push_str("...");
        }
        out
    }

    /// 保留原始换行的多行展示文本（受限于 `max_bytes` UTF-8 字符边界），用于 TUI 渲染 Diff 与详情面板。
    pub fn display_text(&self, max_bytes: usize) -> Option<String> {
        if max_bytes == 0 {
            return None;
        }
        let mut combined = String::new();
        for block in &self.content {
            match block {
                ToolOutputBlock::Text { text } => {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str(text);
                }
                ToolOutputBlock::Image {
                    media_type,
                    source,
                    alt_text,
                } => {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    let kb = source.approx_byte_len().div_ceil(1024);
                    if let Some(alt) = alt_text {
                        let _ = write!(combined, "[image: {alt} ({media_type}, ~{kb} KiB)]");
                    } else {
                        let _ = write!(combined, "[image: {media_type}, ~{kb} KiB]");
                    }
                }
                ToolOutputBlock::Resource {
                    uri,
                    media_type,
                    title,
                    text,
                    ..
                } => {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    let _ = write!(
                        combined,
                        "[resource: {} ({media_type})]",
                        title.as_deref().unwrap_or(uri.as_str())
                    );
                    if let Some(body) = text
                        && !body.trim().is_empty()
                    {
                        combined.push('\n');
                        combined.push_str(body);
                    }
                }
                ToolOutputBlock::TruncatedNotice {
                    original_bytes,
                    kept_bytes,
                    spill_path,
                } => {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    let _ = write!(
                        combined,
                        "[truncated: kept {kept_bytes} of {original_bytes} bytes"
                    );
                    if let Some(path) = spill_path {
                        let _ = write!(combined, ", spilled to {path}");
                    }
                    combined.push(']');
                }
                _ => {}
            }
        }

        if combined.trim().is_empty() {
            return None;
        }

        if combined.len() <= max_bytes {
            return Some(combined);
        }

        let suffix = "\n... [truncated for display]";
        if max_bytes <= suffix.len() {
            let end = medal_protocol::floor_char_boundary(&combined, max_bytes);
            let prefix = &combined[..end];
            return (!prefix.is_empty()).then(|| prefix.to_owned());
        }

        let budget = max_bytes.saturating_sub(suffix.len());
        let end = medal_protocol::floor_char_boundary(&combined, budget);
        let mut truncated = combined[..end].to_owned();
        truncated.push_str(suffix);
        Some(truncated)
    }
}

/// 统一工具端口：内置 Coding 工具、MCP 远端工具、Subagent 委派工具全部实现此 Trait。
///
/// 编写原生 Rust 工具时推荐优先实现 [`crate::TypedTool`]，它会自动包装为本 Trait 并生成 JSON Schema。
#[async_trait]
pub trait Tool: Send + Sync {
    /// 返回工具静态规格（名称、描述、JSON Schema、并发安全属性、安全能力类）。
    fn spec(&self) -> ToolSpec;

    /// 在注入的 [`ToolContext`] 中使用解析后的 JSON 参数执行工具。
    async fn execute(&self, ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError>;

    /// 可选工具级最大超时看门狗上限；返回 `None` 时沿用运行时默认超时。
    fn max_timeout(&self) -> Option<Duration> {
        None
    }

    /// 按单次调用入参动态判定并发安全属性（默认沿用 [`ToolSpec::concurrency`]）。
    ///
    /// 允许如 `spawn_subagent` 这类工具在只读模式下并行执行、而在非只读模式下自动回退为串行屏障。
    fn concurrency_for(&self, _input: &Value) -> ConcurrencySafety {
        self.spec().concurrency
    }
}

/// 动态工具发现端口（用于工具包批量加载及 Phase 2 的 MCP 协议接入）。
///
/// MCP 客户端实现本 Trait 后，远端工具会被自动包装成 `Arc<dyn Tool>` 注册进 `ToolRegistry`，
/// 从而免费获得完整的审批、Hooks、沙箱、超时取消与 Tracing 能力。
#[async_trait]
pub trait ToolProvider: Send + Sync {
    /// 工具提供方标识名（用于日志与诊断）。
    fn name(&self) -> &str;

    /// 发现并返回该提供方暴露的全部工具实例。
    async fn list_tools(&self) -> Result<Vec<Arc<dyn Tool>>, CoreError>;
}

// =============================================================================
// 3. 会话持久化端口（SessionStore）
// =============================================================================

/// 只追加事件溯源会话存储端口（如 `JsonlSessionStore` / `MemorySessionStore`）。
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// 以持久化方式向目标会话日志尾部追加一条不可变事件节点。
    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError>;

    /// 按日志顺序加载指定会话的全部历史事件节点，供 [`crate::SessionState::from_entries`] 重建。
    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError>;

    /// 列举存储中全部已知会话的摘要信息。
    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError>;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_output_preview_normalizes_whitespace_and_truncates_utf8_cleanly() {
        let empty = ToolOutput::text("   \n\t  ");
        assert_eq!(empty.preview(10), "");
        assert_eq!(empty.preview(0), "");

        let spaced = ToolOutput {
            content: vec![
                ToolOutputBlock::text("  hello \n  world "),
                ToolOutputBlock::TruncatedNotice {
                    original_bytes: 100,
                    kept_bytes: 20,
                    spill_path: None,
                },
            ],
            is_error: false,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
        };
        assert_eq!(spaced.preview(11), "hello world...");
        assert_eq!(spaced.preview(5), "hello...");

        let exact = ToolOutput::text("  你好世界  ");
        assert_eq!(exact.preview(4), "你好世界");
        assert_eq!(exact.preview(3), "你好世...");
        assert_eq!(exact.preview(0), "...");
    }

    #[test]
    fn tool_output_display_text_preserves_lines_and_truncates_utf8_safely() {
        assert_eq!(ToolOutput::text("  \n ").display_text(100), None);
        assert_eq!(ToolOutput::text("hello").display_text(0), None);

        let multi = ToolOutput {
            content: vec![
                ToolOutputBlock::text("line 1\nline 2"),
                ToolOutputBlock::TruncatedNotice {
                    original_bytes: 200,
                    kept_bytes: 50,
                    spill_path: Some("/tmp/spill.txt".to_owned()),
                },
            ],
            is_error: false,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
        };
        let full = multi.display_text(1024).unwrap();
        assert!(full.contains("line 1\nline 2"));
        assert!(full.contains("spilled to /tmp/spill.txt"));

        let cjk = ToolOutput::text("你好世界和平".repeat(10));
        let capped = cjk.display_text(40).unwrap();
        assert!(capped.ends_with("... [truncated for display]"));

        // 极小 max_bytes（<= suffix.len()）不应返回空字符串 Some("")，且严守字节上限
        let ascii_long = ToolOutput::text("abcdefghijklmnopqrstuvwxyz0123456789");
        let tiny_ascii = ascii_long.display_text(10).unwrap();
        assert_eq!(tiny_ascii, "abcdefghij");
        assert!(tiny_ascii.len() <= 10);

        assert_eq!(ToolOutput::text("你好世界").display_text(2), None);
        let tiny_cjk = cjk.display_text(5).unwrap();
        assert_eq!(tiny_cjk, "你");
        assert!(tiny_cjk.len() <= 5);
    }
}
