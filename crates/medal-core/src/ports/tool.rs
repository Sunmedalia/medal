//! 工具与动态工具源端口（[`Tool`] & [`ToolProvider`]）及其执行上下文、输出与交互提问句柄。

use std::fmt::{self, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use medal_protocol::{
    AgentEvent, ConcurrencySafety, SessionId, TodoItem, TokenUsage, ToolCallId, ToolOutputBlock,
    ToolSpec, TurnId, UserQuestionRequest, UserQuestionResponse,
};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::ExecutionSandbox;
use crate::error::{CoreError, ToolError};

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

/// 工具在 OS 沙箱内执行失败且高度疑似被沙箱策略拦截时，附带的最小权限原地升级重试建议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRetryProposal {
    /// 展示给操作员的拦截原因与建议升级说明。
    pub reason: String,
    /// 应用了最小权限补丁的完整工具 JSON 入参（用于原地二次审批与重试）。
    pub patched_input: Value,
    /// 是否升级为完全脱沙箱执行（`bypass_sandbox: true`）。
    pub is_bypass_sandbox: bool,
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
    /// 若在 OS 沙箱内执行失败且疑似由沙箱拦截引起，附带原地最小权限升级重试建议。
    pub sandbox_retry: Option<SandboxRetryProposal>,
}

impl ToolOutput {
    /// 构造成功的纯文本工具输出。
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolOutputBlock::text(text)],
            is_error: false,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
            sandbox_retry: None,
        }
    }

    /// 构造包含任意多模态输出块（文本/图片/资源）的工具输出。
    pub fn blocks(content: Vec<ToolOutputBlock>) -> Self {
        Self {
            content,
            is_error: false,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
            sandbox_retry: None,
        }
    }

    /// 构造模型可自纠错的错误输出。
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ToolOutputBlock::text(message)],
            is_error: true,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
            sandbox_retry: None,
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

    /// 附加 OS 沙箱拦截后的原地最小权限升级重试建议。
    #[must_use]
    pub fn with_sandbox_retry(mut self, proposal: SandboxRetryProposal) -> Self {
        self.sandbox_retry = Some(proposal);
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
