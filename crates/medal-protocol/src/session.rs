//! 事件溯源会话 DAG 节点模型与会话列表摘要元数据。
//!
//! # 设计要点
//! 会话历史被建模为**只追加（Append-Only）的有向无环树（DAG）**：
//! - 每条 [`SessionEntry`] 一经写入永不修改；
//! - 上下文压缩不是删除历史，而是追加一条 [`EntryPayload::CompactionCheckpoint`]；
//! - 会话分叉（Fork）只需把后续节点的 `parent_id` 指向任意历史 [`EntryId`]。

use std::fmt;

use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::PROTOCOL_SCHEMA_VERSION;
use crate::id::{EntryId, SessionId, ToolCallId, TurnId};
use crate::message::{ContentBlock, StopReason, TokenUsage, tagged};
use crate::policy::{ApprovalDecision, PolicyMode, ReviewAudit};
use crate::thinking::{ReasoningEffort, ThinkingConfig};

/// 结构化任务项的执行状态（用于 `todo_write` 与会话进度跟踪）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// 待开始。
    Pending,
    /// 进行中。
    InProgress,
    /// 已完成。
    Completed,
    /// 已取消或不再需要。
    Cancelled,
}

/// 会话级结构化任务清单中的单条任务记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    /// 任务唯一标识（如 `"1"`、`"step-a"`）。
    pub id: String,
    /// 简洁清晰的任务内容描述。
    pub content: String,
    /// 当前任务状态。
    pub status: TodoStatus,
}

/// 只追加会话 DAG 中的单个不可变事件节点。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    /// 持久化格式版本号，便于未来向前兼容升级。
    pub schema_version: u16,
    /// 该事件节点的全局唯一时间有序 ID。
    pub id: EntryId,
    /// 在 DAG 中的父节点 ID（`SessionCreated` 根节点为 `None`；指向历史节点即产生分支）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<EntryId>,
    /// 创建时间戳（UTC Unix 毫秒）。
    pub timestamp_ms: i64,
    /// 事件载荷。
    pub payload: EntryPayload,
}

impl SessionEntry {
    /// 构造一条带有当前 [`PROTOCOL_SCHEMA_VERSION`] 的新事件节点。
    pub fn new(parent_id: Option<EntryId>, timestamp_ms: i64, payload: EntryPayload) -> Self {
        Self {
            schema_version: PROTOCOL_SCHEMA_VERSION,
            id: EntryId::new(),
            parent_id,
            timestamp_ms,
            payload,
        }
    }
}

/// 持久化到会话日志中的全部事件载荷枚举。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntryPayload {
    /// 会话初始化根节点，固化默认模型、Provider、基础系统提示词、初始思考/策略模式与工作区路径。
    SessionCreated {
        /// 会话默认模型标识。
        model: String,
        /// 可选的 Provider 标识（便于多网关同名模型恢复时准确还原目标 Provider）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        /// 定义智能体行为的基础 System Prompt。
        system_prompt: String,
        /// 创建该会话时绑定的工作区根目录（便于 `-c/--continue` 按项目恢复）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_root: Option<String>,
        /// 创建该会话时的初始思考/推理配置（旧版日志为 `None`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<ThinkingConfig>,
        /// 创建该会话时的初始策略模式（旧版日志为 `None`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy_mode: Option<PolicyMode>,
    },
    /// 用户输入的提示词或运行中注入的 `Steer` 纠偏内容。
    UserMessage {
        /// 有序用户内容块。
        content: Vec<ContentBlock>,
    },
    /// 单轮 Turn 中一次模型推理步的完整输出。
    AssistantMessage {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 助手输出内容块（文本、思考、工具调用）。
        content: Vec<ContentBlock>,
        /// 该推理步厂商上报的 Token 消耗。
        usage: TokenUsage,
        /// 该推理步停止原因。
        stop_reason: StopReason,
    },
    /// 与紧邻前序助手工具调用对应的批量执行结果。
    ToolResults {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 按调用顺序排列的 [`ContentBlock::ToolResult`] 列表。
        results: Vec<ContentBlock>,
        /// 本批工具执行期间委派给子代理消耗的累计 Token（无子代理调用或旧版日志默认全零）。
        #[serde(default, skip_serializing_if = "TokenUsage::is_empty")]
        delegated_usage: TokenUsage,
    },
    /// 会话活跃分支上的结构化任务清单快照（由 `todo_write` 写入，支持分叉与回退）。
    TodoListUpdated {
        /// 最新的有序任务项列表。
        items: Vec<TodoItem>,
    },
    /// 审计事件：记录人工审批决议，确保每一次高危放行/拒绝都有据可查。
    ApprovalRecorded {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 需审批的工具调用 ID。
        call_id: ToolCallId,
        /// 工具名称。
        tool_name: String,
        /// 最终审批决议。
        decision: ApprovalDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review: Option<Box<crate::policy::ReviewAudit>>,
    },
    /// 只追加压缩检查点：将活跃分支上截至 `covers_up_to` 的历史浓缩为摘要。
    ///
    /// 上下文投影器会自动从活跃分支上最新的检查点出发向后拼装消息，既保住完整历史
    /// 供回放/分叉，又让后续多轮请求保持稳定前缀以命中 Prompt Cache。
    CompactionCheckpoint {
        /// 作为后续投影起点的压缩摘要文本。
        summary: String,
        /// 本摘要覆盖到的最新历史节点 ID（支持全量压缩或保留尾部若干轮的滑动压缩）。
        covers_up_to: EntryId,
        /// 被本检查点浓缩的原始条目数量。
        original_entry_count: usize,
        /// 摘要本身的估算 Token 数。
        estimated_tokens: u64,
        /// 生成本次压缩摘要消耗的真实模型 Token 用量（旧版日志与确定性压缩默认全零）。
        #[serde(default, skip_serializing_if = "TokenUsage::is_empty")]
        usage: TokenUsage,
    },
    /// 只追加粘性微压缩水位：投影时将截至 `covers_up_to` 的大型旧工具输出折叠为轻量占位符。
    ///
    /// 原始 `ToolResults` 节点在 DAG 中完整保留，不影响 `/rewind`、`/fullscreen` 展开或审计回放。
    ToolResultsPruned {
        /// 折叠覆盖到的最新历史节点 ID。
        covers_up_to: EntryId,
        /// 本次被折叠的大型工具输出块数量。
        pruned_count: usize,
        /// 估算节省的原始输出字节数。
        saved_bytes: usize,
    },
    /// 推理/思考配置变更记录（由 `/effort` 或 `Command::SetThinking` 触发，重启恢复可延续）。
    ThinkingChanged {
        /// 变更后的思考配置。
        thinking: ThinkingConfig,
    },
    /// 分支切换审计记录（由 `/fork` 或 `/rewind` 触发，保证重启后仍准确停留在目标分叉点）。
    BranchSwitched {
        /// 切换到的目标历史节点 ID。
        target_entry_id: EntryId,
    },
    /// 审计事件：记录策略模式（如切换为 `BypassApprovals` / `Yolo`）的变更。
    PolicyModeChanged {
        /// 变更前的策略模式。
        previous: PolicyMode,
        /// 变更后的当前策略模式。
        current: PolicyMode,
    },
    /// 会话重命名记录（由 `/rename` 或 `sessions rename` 触发）。
    SessionRenamed {
        /// 新的会话人类可读标题。
        title: String,
    },
    /// 会话运行中热切换模型的审计记录（由 `/model` 触发）。
    ModelChanged {
        /// 变更前的模型标识。
        previous: String,
        /// 变更后的模型标识。
        current: String,
        /// 可选的变更后 Provider 标识（旧版日志为 `None`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// 模型或提供商与策略模式在同一次热重载中改变，作为单个提交回放。
    ModelAndPolicyChanged {
        /// 变更前的模型。
        previous: String,
        /// 生效的模型。
        current: String,
        /// 生效的提供商。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        /// 变更前的模式。
        previous_mode: PolicyMode,
        /// 生效的模式。
        current_mode: PolicyMode,
    },
    /// 审计/调试用系统备注（默认不投影进模型上下文）。
    SystemNote {
        /// 备注文本。
        note: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EntryPayloadTag {
    SessionCreated,
    UserMessage,
    AssistantMessage,
    ToolResults,
    TodoListUpdated,
    ApprovalRecorded,
    CompactionCheckpoint,
    ToolResultsPruned,
    ThinkingChanged,
    BranchSwitched,
    PolicyModeChanged,
    SessionRenamed,
    ModelChanged,
    ModelAndPolicyChanged,
    SystemNote,
}

impl EntryPayload {
    fn de_session_created<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Model,
            Provider,
            SystemPrompt,
            WorkspaceRoot,
            Thinking,
            PolicyMode,
            #[serde(other)]
            Ignore,
        }
        let mut model: Option<String> = None;
        let mut provider: Option<Option<String>> = None;
        let mut system_prompt: Option<String> = None;
        let mut workspace_root: Option<Option<String>> = None;
        let mut thinking: Option<Option<ThinkingConfig>> = None;
        let mut policy_mode: Option<Option<PolicyMode>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Model => {
                    if model.is_some() {
                        return Err(de::Error::duplicate_field("model"));
                    }
                    model = Some(map.next_value()?);
                }
                Field::Provider => {
                    if provider.is_some() {
                        return Err(de::Error::duplicate_field("provider"));
                    }
                    provider = Some(map.next_value()?);
                }
                Field::SystemPrompt => {
                    if system_prompt.is_some() {
                        return Err(de::Error::duplicate_field("system_prompt"));
                    }
                    system_prompt = Some(map.next_value()?);
                }
                Field::WorkspaceRoot => {
                    if workspace_root.is_some() {
                        return Err(de::Error::duplicate_field("workspace_root"));
                    }
                    workspace_root = Some(map.next_value()?);
                }
                Field::Thinking => {
                    if thinking.is_some() {
                        return Err(de::Error::duplicate_field("thinking"));
                    }
                    thinking = Some(map.next_value()?);
                }
                Field::PolicyMode => {
                    if policy_mode.is_some() {
                        return Err(de::Error::duplicate_field("policy_mode"));
                    }
                    policy_mode = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::SessionCreated {
            model: model.ok_or_else(|| de::Error::missing_field("model"))?,
            provider: provider.flatten(),
            system_prompt: system_prompt
                .ok_or_else(|| de::Error::missing_field("system_prompt"))?,
            workspace_root: workspace_root.flatten(),
            thinking: thinking.flatten(),
            policy_mode: policy_mode.flatten(),
        })
    }

    fn de_user_message<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Content,
            #[serde(other)]
            Ignore,
        }
        let mut content: Option<Vec<ContentBlock>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Content => {
                    if content.is_some() {
                        return Err(de::Error::duplicate_field("content"));
                    }
                    content = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::UserMessage {
            content: content.ok_or_else(|| de::Error::missing_field("content"))?,
        })
    }

    fn de_assistant_message<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            TurnId,
            Content,
            Usage,
            StopReason,
            #[serde(other)]
            Ignore,
        }
        let mut turn_id: Option<TurnId> = None;
        let mut content: Option<Vec<ContentBlock>> = None;
        let mut usage: Option<TokenUsage> = None;
        let mut stop_reason: Option<StopReason> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::TurnId => {
                    if turn_id.is_some() {
                        return Err(de::Error::duplicate_field("turn_id"));
                    }
                    turn_id = Some(map.next_value()?);
                }
                Field::Content => {
                    if content.is_some() {
                        return Err(de::Error::duplicate_field("content"));
                    }
                    content = Some(map.next_value()?);
                }
                Field::Usage => {
                    if usage.is_some() {
                        return Err(de::Error::duplicate_field("usage"));
                    }
                    usage = Some(map.next_value()?);
                }
                Field::StopReason => {
                    if stop_reason.is_some() {
                        return Err(de::Error::duplicate_field("stop_reason"));
                    }
                    stop_reason = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::AssistantMessage {
            turn_id: turn_id.ok_or_else(|| de::Error::missing_field("turn_id"))?,
            content: content.ok_or_else(|| de::Error::missing_field("content"))?,
            usage: usage.ok_or_else(|| de::Error::missing_field("usage"))?,
            stop_reason: stop_reason.ok_or_else(|| de::Error::missing_field("stop_reason"))?,
        })
    }

    fn de_tool_results<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            TurnId,
            Results,
            DelegatedUsage,
            #[serde(other)]
            Ignore,
        }
        let mut turn_id: Option<TurnId> = None;
        let mut results: Option<Vec<ContentBlock>> = None;
        let mut delegated_usage: Option<TokenUsage> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::TurnId => {
                    if turn_id.is_some() {
                        return Err(de::Error::duplicate_field("turn_id"));
                    }
                    turn_id = Some(map.next_value()?);
                }
                Field::Results => {
                    if results.is_some() {
                        return Err(de::Error::duplicate_field("results"));
                    }
                    results = Some(map.next_value()?);
                }
                Field::DelegatedUsage => {
                    if delegated_usage.is_some() {
                        return Err(de::Error::duplicate_field("delegated_usage"));
                    }
                    delegated_usage = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::ToolResults {
            turn_id: turn_id.ok_or_else(|| de::Error::missing_field("turn_id"))?,
            results: results.ok_or_else(|| de::Error::missing_field("results"))?,
            delegated_usage: delegated_usage.unwrap_or_default(),
        })
    }

    fn de_todo_list_updated<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Items,
            #[serde(other)]
            Ignore,
        }
        let mut items: Option<Vec<TodoItem>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Items => {
                    if items.is_some() {
                        return Err(de::Error::duplicate_field("items"));
                    }
                    items = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::TodoListUpdated {
            items: items.ok_or_else(|| de::Error::missing_field("items"))?,
        })
    }

    fn de_approval_recorded<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            TurnId,
            CallId,
            ToolName,
            Decision,
            Review,
            #[serde(other)]
            Ignore,
        }
        let mut turn_id: Option<TurnId> = None;
        let mut call_id: Option<ToolCallId> = None;
        let mut tool_name: Option<String> = None;
        let mut decision: Option<ApprovalDecision> = None;
        let mut review: Option<Option<Box<ReviewAudit>>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::TurnId => {
                    if turn_id.is_some() {
                        return Err(de::Error::duplicate_field("turn_id"));
                    }
                    turn_id = Some(map.next_value()?);
                }
                Field::CallId => {
                    if call_id.is_some() {
                        return Err(de::Error::duplicate_field("call_id"));
                    }
                    call_id = Some(map.next_value()?);
                }
                Field::ToolName => {
                    if tool_name.is_some() {
                        return Err(de::Error::duplicate_field("tool_name"));
                    }
                    tool_name = Some(map.next_value()?);
                }
                Field::Decision => {
                    if decision.is_some() {
                        return Err(de::Error::duplicate_field("decision"));
                    }
                    decision = Some(map.next_value()?);
                }
                Field::Review => {
                    if review.is_some() {
                        return Err(de::Error::duplicate_field("review"));
                    }
                    review = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::ApprovalRecorded {
            turn_id: turn_id.ok_or_else(|| de::Error::missing_field("turn_id"))?,
            call_id: call_id.ok_or_else(|| de::Error::missing_field("call_id"))?,
            tool_name: tool_name.ok_or_else(|| de::Error::missing_field("tool_name"))?,
            decision: decision.ok_or_else(|| de::Error::missing_field("decision"))?,
            review: review.flatten(),
        })
    }

    fn de_compaction_checkpoint<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Summary,
            CoversUpTo,
            OriginalEntryCount,
            EstimatedTokens,
            Usage,
            #[serde(other)]
            Ignore,
        }
        let mut summary: Option<String> = None;
        let mut covers_up_to: Option<EntryId> = None;
        let mut original_entry_count: Option<usize> = None;
        let mut estimated_tokens: Option<u64> = None;
        let mut usage: Option<TokenUsage> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Summary => {
                    if summary.is_some() {
                        return Err(de::Error::duplicate_field("summary"));
                    }
                    summary = Some(map.next_value()?);
                }
                Field::CoversUpTo => {
                    if covers_up_to.is_some() {
                        return Err(de::Error::duplicate_field("covers_up_to"));
                    }
                    covers_up_to = Some(map.next_value()?);
                }
                Field::OriginalEntryCount => {
                    if original_entry_count.is_some() {
                        return Err(de::Error::duplicate_field("original_entry_count"));
                    }
                    original_entry_count = Some(map.next_value()?);
                }
                Field::EstimatedTokens => {
                    if estimated_tokens.is_some() {
                        return Err(de::Error::duplicate_field("estimated_tokens"));
                    }
                    estimated_tokens = Some(map.next_value()?);
                }
                Field::Usage => {
                    if usage.is_some() {
                        return Err(de::Error::duplicate_field("usage"));
                    }
                    usage = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::CompactionCheckpoint {
            summary: summary.ok_or_else(|| de::Error::missing_field("summary"))?,
            covers_up_to: covers_up_to.ok_or_else(|| de::Error::missing_field("covers_up_to"))?,
            original_entry_count: original_entry_count
                .ok_or_else(|| de::Error::missing_field("original_entry_count"))?,
            estimated_tokens: estimated_tokens
                .ok_or_else(|| de::Error::missing_field("estimated_tokens"))?,
            usage: usage.unwrap_or_default(),
        })
    }

    fn de_tool_results_pruned<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            CoversUpTo,
            PrunedCount,
            SavedBytes,
            #[serde(other)]
            Ignore,
        }
        let mut covers_up_to: Option<EntryId> = None;
        let mut pruned_count: Option<usize> = None;
        let mut saved_bytes: Option<usize> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::CoversUpTo => {
                    if covers_up_to.is_some() {
                        return Err(de::Error::duplicate_field("covers_up_to"));
                    }
                    covers_up_to = Some(map.next_value()?);
                }
                Field::PrunedCount => {
                    if pruned_count.is_some() {
                        return Err(de::Error::duplicate_field("pruned_count"));
                    }
                    pruned_count = Some(map.next_value()?);
                }
                Field::SavedBytes => {
                    if saved_bytes.is_some() {
                        return Err(de::Error::duplicate_field("saved_bytes"));
                    }
                    saved_bytes = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::ToolResultsPruned {
            covers_up_to: covers_up_to.ok_or_else(|| de::Error::missing_field("covers_up_to"))?,
            pruned_count: pruned_count.ok_or_else(|| de::Error::missing_field("pruned_count"))?,
            saved_bytes: saved_bytes.ok_or_else(|| de::Error::missing_field("saved_bytes"))?,
        })
    }

    fn de_thinking_changed<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Thinking,
            #[serde(other)]
            Ignore,
        }
        let mut thinking: Option<ThinkingConfig> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Thinking => {
                    if thinking.is_some() {
                        return Err(de::Error::duplicate_field("thinking"));
                    }
                    thinking = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::ThinkingChanged {
            thinking: thinking.ok_or_else(|| de::Error::missing_field("thinking"))?,
        })
    }

    fn de_branch_switched<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            TargetEntryId,
            #[serde(other)]
            Ignore,
        }
        let mut target_entry_id: Option<EntryId> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::TargetEntryId => {
                    if target_entry_id.is_some() {
                        return Err(de::Error::duplicate_field("target_entry_id"));
                    }
                    target_entry_id = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::BranchSwitched {
            target_entry_id: target_entry_id
                .ok_or_else(|| de::Error::missing_field("target_entry_id"))?,
        })
    }

    fn de_policy_mode_changed<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Previous,
            Current,
            #[serde(other)]
            Ignore,
        }
        let mut previous: Option<PolicyMode> = None;
        let mut current: Option<PolicyMode> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Previous => {
                    if previous.is_some() {
                        return Err(de::Error::duplicate_field("previous"));
                    }
                    previous = Some(map.next_value()?);
                }
                Field::Current => {
                    if current.is_some() {
                        return Err(de::Error::duplicate_field("current"));
                    }
                    current = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::PolicyModeChanged {
            previous: previous.ok_or_else(|| de::Error::missing_field("previous"))?,
            current: current.ok_or_else(|| de::Error::missing_field("current"))?,
        })
    }

    fn de_session_renamed<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Title,
            #[serde(other)]
            Ignore,
        }
        let mut title: Option<String> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Title => {
                    if title.is_some() {
                        return Err(de::Error::duplicate_field("title"));
                    }
                    title = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::SessionRenamed {
            title: title.ok_or_else(|| de::Error::missing_field("title"))?,
        })
    }

    fn de_model_changed<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Previous,
            Current,
            Provider,
            #[serde(other)]
            Ignore,
        }
        let mut previous: Option<String> = None;
        let mut current: Option<String> = None;
        let mut provider: Option<Option<String>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Previous => {
                    if previous.is_some() {
                        return Err(de::Error::duplicate_field("previous"));
                    }
                    previous = Some(map.next_value()?);
                }
                Field::Current => {
                    if current.is_some() {
                        return Err(de::Error::duplicate_field("current"));
                    }
                    current = Some(map.next_value()?);
                }
                Field::Provider => {
                    if provider.is_some() {
                        return Err(de::Error::duplicate_field("provider"));
                    }
                    provider = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::ModelChanged {
            previous: previous.ok_or_else(|| de::Error::missing_field("previous"))?,
            current: current.ok_or_else(|| de::Error::missing_field("current"))?,
            provider: provider.flatten(),
        })
    }

    fn de_model_and_policy_changed<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Previous,
            Current,
            Provider,
            PreviousMode,
            CurrentMode,
            #[serde(other)]
            Ignore,
        }
        let mut previous: Option<String> = None;
        let mut current: Option<String> = None;
        let mut provider: Option<Option<String>> = None;
        let mut previous_mode: Option<PolicyMode> = None;
        let mut current_mode: Option<PolicyMode> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Previous => {
                    if previous.is_some() {
                        return Err(de::Error::duplicate_field("previous"));
                    }
                    previous = Some(map.next_value()?);
                }
                Field::Current => {
                    if current.is_some() {
                        return Err(de::Error::duplicate_field("current"));
                    }
                    current = Some(map.next_value()?);
                }
                Field::Provider => {
                    if provider.is_some() {
                        return Err(de::Error::duplicate_field("provider"));
                    }
                    provider = Some(map.next_value()?);
                }
                Field::PreviousMode => {
                    if previous_mode.is_some() {
                        return Err(de::Error::duplicate_field("previous_mode"));
                    }
                    previous_mode = Some(map.next_value()?);
                }
                Field::CurrentMode => {
                    if current_mode.is_some() {
                        return Err(de::Error::duplicate_field("current_mode"));
                    }
                    current_mode = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::ModelAndPolicyChanged {
            previous: previous.ok_or_else(|| de::Error::missing_field("previous"))?,
            current: current.ok_or_else(|| de::Error::missing_field("current"))?,
            provider: provider.flatten(),
            previous_mode: previous_mode
                .ok_or_else(|| de::Error::missing_field("previous_mode"))?,
            current_mode: current_mode.ok_or_else(|| de::Error::missing_field("current_mode"))?,
        })
    }

    fn de_system_note<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Note,
            #[serde(other)]
            Ignore,
        }
        let mut note: Option<String> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Kind => return Err(de::Error::duplicate_field("kind")),
                Field::Note => {
                    if note.is_some() {
                        return Err(de::Error::duplicate_field("note"));
                    }
                    note = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::SystemNote {
            note: note.ok_or_else(|| de::Error::missing_field("note"))?,
        })
    }
}

impl<'de> tagged::TaggedVariant<'de> for EntryPayload {
    type Tag = EntryPayloadTag;

    fn deserialize_variant<A: MapAccess<'de>>(
        tag: Self::Tag,
        map: &mut A,
    ) -> Result<Self, A::Error> {
        match tag {
            EntryPayloadTag::SessionCreated => Self::de_session_created(map),
            EntryPayloadTag::UserMessage => Self::de_user_message(map),
            EntryPayloadTag::AssistantMessage => Self::de_assistant_message(map),
            EntryPayloadTag::ToolResults => Self::de_tool_results(map),
            EntryPayloadTag::TodoListUpdated => Self::de_todo_list_updated(map),
            EntryPayloadTag::ApprovalRecorded => Self::de_approval_recorded(map),
            EntryPayloadTag::CompactionCheckpoint => Self::de_compaction_checkpoint(map),
            EntryPayloadTag::ToolResultsPruned => Self::de_tool_results_pruned(map),
            EntryPayloadTag::ThinkingChanged => Self::de_thinking_changed(map),
            EntryPayloadTag::BranchSwitched => Self::de_branch_switched(map),
            EntryPayloadTag::PolicyModeChanged => Self::de_policy_mode_changed(map),
            EntryPayloadTag::SessionRenamed => Self::de_session_renamed(map),
            EntryPayloadTag::ModelChanged => Self::de_model_changed(map),
            EntryPayloadTag::ModelAndPolicyChanged => Self::de_model_and_policy_changed(map),
            EntryPayloadTag::SystemNote => Self::de_system_note(map),
        }
    }
}

impl<'de> Deserialize<'de> for EntryPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryPayloadVisitor;

        impl<'de> Visitor<'de> for EntryPayloadVisitor {
            type Value = EntryPayload;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tagged EntryPayload object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                tagged::deserialize_tagged_map(map, "kind")
            }
        }

        deserializer.deserialize_map(EntryPayloadVisitor)
    }
}

/// 列出历史会话时返回的轻量摘要元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// 会话唯一 ID。
    pub id: SessionId,
    /// 可选的人类可读标题（例如从首条用户消息提炼）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 会话配置的模型名。
    pub model: String,
    /// 会话活跃分支关联的 Provider 标识（历史旧日志可能为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 创建该会话时的工作区根目录（历史旧日志可能为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    /// 会话活跃分支最新生效的策略模式（历史旧日志可能为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_mode: Option<PolicyMode>,
    /// 会话活跃分支最新生效的推理档位（历史旧日志或关闭思考时为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_effort: Option<ReasoningEffort>,
    /// 会话创建时间（UTC Unix 毫秒）。
    pub created_at_ms: i64,
    /// 最近活跃时间（UTC Unix 毫秒）。
    pub updated_at_ms: i64,
    /// 全部分支累计持久化事件总数。
    pub entry_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_entry_compaction_round_trip() {
        let root = SessionEntry::new(
            None,
            1_700_000_000_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-4".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "You are a helpful coding agent.".to_owned(),
                workspace_root: Some("/tmp/ws".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::High)),
                policy_mode: Some(PolicyMode::AutoEdit),
            },
        );
        let checkpoint = SessionEntry::new(
            Some(root.id),
            1_700_000_001_000,
            EntryPayload::CompactionCheckpoint {
                summary: "Prior work summarized.".to_owned(),
                covers_up_to: root.id,
                original_entry_count: 1,
                estimated_tokens: 12,
                usage: TokenUsage {
                    input_tokens: 500,
                    output_tokens: 80,
                    cache_read_tokens: 2_000,
                    cache_write_tokens: 0,
                },
            },
        );

        let line = serde_json::to_string(&checkpoint).unwrap();
        assert!(line.contains(r#""kind":"compaction_checkpoint""#));
        let decoded: SessionEntry = serde_json::from_str(&line).unwrap();
        assert_eq!(checkpoint, decoded);
        assert_eq!(decoded.schema_version, PROTOCOL_SCHEMA_VERSION);

        let mode_entry = SessionEntry::new(
            Some(checkpoint.id),
            1_700_000_002_000,
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::Yolo,
            },
        );
        let mode_line = serde_json::to_string(&mode_entry).unwrap();
        assert!(mode_line.contains(r#""kind":"policy_mode_changed""#));
        let decoded_mode: SessionEntry = serde_json::from_str(&mode_line).unwrap();
        assert_eq!(mode_entry, decoded_mode);

        let renamed = SessionEntry::new(
            Some(mode_entry.id),
            1_700_000_003_000,
            EntryPayload::SessionRenamed {
                title: "refactor cli".to_owned(),
            },
        );
        let decoded_renamed: SessionEntry =
            serde_json::from_str(&serde_json::to_string(&renamed).unwrap()).unwrap();
        assert_eq!(renamed, decoded_renamed);

        let model_changed = SessionEntry::new(
            Some(renamed.id),
            1_700_000_004_000,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-4".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        let decoded_model_changed: SessionEntry =
            serde_json::from_str(&serde_json::to_string(&model_changed).unwrap()).unwrap();
        assert_eq!(model_changed, decoded_model_changed);

        // 向后兼容：旧版缺少 workspace_root 的 SessionCreated JSON 应顺利反序列化。
        let legacy_json = format!(
            r#"{{"schema_version":1,"id":"{}","timestamp_ms":100,"payload":{{"kind":"session_created","model":"claude-sonnet-5-6","system_prompt":"sys"}}}}"#,
            root.id
        );
        let decoded_legacy: SessionEntry = serde_json::from_str(&legacy_json).unwrap();
        assert!(matches!(
            decoded_legacy.payload,
            EntryPayload::SessionCreated {
                workspace_root: None,
                ..
            }
        ));
    }

    #[test]
    fn phase2_entry_payloads_and_legacy_checkpoint_round_trip() {
        let root = SessionEntry::new(
            None,
            1_700_000_000_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        // 新载荷往返与旧版无 usage 字段的 CompactionCheckpoint 兼容
        let pruned = SessionEntry::new(
            Some(root.id),
            1_700_000_005_000,
            EntryPayload::ToolResultsPruned {
                covers_up_to: root.id,
                pruned_count: 3,
                saved_bytes: 18_432,
            },
        );
        let decoded_pruned: SessionEntry =
            serde_json::from_str(&serde_json::to_string(&pruned).unwrap()).unwrap();
        assert_eq!(pruned, decoded_pruned);

        let thinking_entry = SessionEntry::new(
            Some(root.id),
            1_700_000_006_000,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(crate::ReasoningEffort::High),
            },
        );
        let decoded_thinking: SessionEntry =
            serde_json::from_str(&serde_json::to_string(&thinking_entry).unwrap()).unwrap();
        assert_eq!(thinking_entry, decoded_thinking);

        let switched = SessionEntry::new(
            Some(root.id),
            1_700_000_007_000,
            EntryPayload::BranchSwitched {
                target_entry_id: root.id,
            },
        );
        let decoded_switched: SessionEntry =
            serde_json::from_str(&serde_json::to_string(&switched).unwrap()).unwrap();
        assert_eq!(switched, decoded_switched);

        let legacy_cp_json = format!(
            r#"{{"schema_version":1,"id":"{}","parent_id":"{}","timestamp_ms":200,"payload":{{"kind":"compaction_checkpoint","summary":"old","covers_up_to":"{}","original_entry_count":2,"estimated_tokens":10}}}}"#,
            EntryId::new(),
            root.id,
            root.id
        );
        let decoded_legacy_cp: SessionEntry = serde_json::from_str(&legacy_cp_json).unwrap();
        assert!(matches!(
            decoded_legacy_cp.payload,
            EntryPayload::CompactionCheckpoint { usage, .. } if usage.is_empty()
        ));
    }

    #[test]
    fn phase3_todo_and_delegated_usage_round_trip() {
        let root = SessionEntry::new(
            None,
            1_700_000_000_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let todo_entry = SessionEntry::new(
            Some(root.id),
            1_700_000_001_000,
            EntryPayload::TodoListUpdated {
                items: vec![
                    TodoItem {
                        id: "1".to_owned(),
                        content: "Inspect architecture".to_owned(),
                        status: TodoStatus::Completed,
                    },
                    TodoItem {
                        id: "2".to_owned(),
                        content: "Implement feature".to_owned(),
                        status: TodoStatus::InProgress,
                    },
                ],
            },
        );
        let decoded_todo: SessionEntry =
            serde_json::from_str(&serde_json::to_string(&todo_entry).unwrap()).unwrap();
        assert_eq!(todo_entry, decoded_todo);

        let tr_entry = SessionEntry::new(
            Some(todo_entry.id),
            1_700_000_002_000,
            EntryPayload::ToolResults {
                turn_id: TurnId::new(),
                results: vec![ContentBlock::tool_result_text(
                    ToolCallId::new("c1").unwrap(),
                    "ok",
                    false,
                )],
                delegated_usage: TokenUsage {
                    input_tokens: 1_200,
                    output_tokens: 300,
                    cache_read_tokens: 400,
                    cache_write_tokens: 0,
                },
            },
        );
        let decoded_tr: SessionEntry =
            serde_json::from_str(&serde_json::to_string(&tr_entry).unwrap()).unwrap();
        assert_eq!(tr_entry, decoded_tr);

        // 向后兼容：旧版缺少 delegated_usage 的 ToolResults JSON 应顺利反序列化。
        let legacy_tr_json = format!(
            r#"{{"schema_version":1,"id":"{}","parent_id":"{}","timestamp_ms":300,"payload":{{"kind":"tool_results","turn_id":"{}","results":[]}}}}"#,
            EntryId::new(),
            root.id,
            TurnId::new()
        );
        let decoded_legacy_tr: SessionEntry = serde_json::from_str(&legacy_tr_json).unwrap();
        assert!(matches!(
            decoded_legacy_tr.payload,
            EntryPayload::ToolResults { delegated_usage, .. } if delegated_usage.is_empty()
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn entry_payload_all_variants_out_of_order_and_malformed_cases() {
        use crate::id::ApprovalId;
        use crate::policy::{ApprovalDecision, ApprovalKind, ReviewAudit, ReviewOutcome};

        let root_id = EntryId::new();
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("call_all").unwrap();

        let all_variants = vec![
            EntryPayload::SessionCreated {
                model: "m1".to_owned(),
                provider: Some("p1".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/ws".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::High)),
                policy_mode: Some(PolicyMode::Standard),
            },
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("hi")],
            },
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![ContentBlock::text("hello")],
                usage: TokenUsage {
                    input_tokens: 1,
                    output_tokens: 2,
                    cache_read_tokens: 3,
                    cache_write_tokens: 4,
                },
                stop_reason: StopReason::EndTurn,
            },
            EntryPayload::ToolResults {
                turn_id,
                results: vec![ContentBlock::tool_result_text(call_id.clone(), "ok", false)],
                delegated_usage: TokenUsage::default(),
            },
            EntryPayload::TodoListUpdated {
                items: vec![TodoItem {
                    id: "1".to_owned(),
                    content: "ship".to_owned(),
                    status: TodoStatus::Completed,
                }],
            },
            EntryPayload::ApprovalRecorded {
                turn_id,
                call_id,
                tool_name: "shell_exec".to_owned(),
                decision: ApprovalDecision::ApproveOnce,
                review: Some(Box::new(ReviewAudit {
                    approval_id: ApprovalId::new(),
                    reviewer: "auto".to_owned(),
                    kind: ApprovalKind::ToolCall,
                    outcome: ReviewOutcome::ApproveOnce,
                    reason: "safe".to_owned(),
                    latency_ms: 5,
                    usage: TokenUsage::default(),
                })),
            },
            EntryPayload::CompactionCheckpoint {
                summary: "sum".to_owned(),
                covers_up_to: root_id,
                original_entry_count: 5,
                estimated_tokens: 100,
                usage: TokenUsage::default(),
            },
            EntryPayload::ToolResultsPruned {
                covers_up_to: root_id,
                pruned_count: 2,
                saved_bytes: 1024,
            },
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::budget(2048),
            },
            EntryPayload::BranchSwitched {
                target_entry_id: root_id,
            },
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::Yolo,
            },
            EntryPayload::SessionRenamed {
                title: "t".to_owned(),
            },
            EntryPayload::ModelChanged {
                previous: "a".to_owned(),
                current: "b".to_owned(),
                provider: None,
            },
            EntryPayload::ModelAndPolicyChanged {
                previous: "a".to_owned(),
                current: "b".to_owned(),
                provider: Some("p".to_owned()),
                previous_mode: PolicyMode::Standard,
                current_mode: PolicyMode::AutoEdit,
            },
            EntryPayload::SystemNote {
                note: "debug".to_owned(),
            },
        ];

        for payload in all_variants {
            let entry = SessionEntry::new(Some(root_id), 42, payload.clone());
            let json = serde_json::to_string(&entry).unwrap();
            let decoded: SessionEntry = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, entry);

            // Reorder payload JSON keys so "kind" comes last and include an unknown field.
            let mut val = serde_json::to_value(&payload).unwrap();
            let obj = val.as_object_mut().unwrap();
            let kind = obj.remove("kind").unwrap();
            let mut reordered = serde_json::Map::new();
            reordered.insert("unknown_extra_field".to_owned(), serde_json::json!([1, 2]));
            for (k, v) in std::mem::take(obj) {
                reordered.insert(k, v);
            }
            reordered.insert("kind".to_owned(), kind);
            let raw = serde_json::to_string(&serde_json::Value::Object(reordered)).unwrap();
            let decoded_reordered: EntryPayload = serde_json::from_str(&raw).unwrap();
            assert_eq!(decoded_reordered, payload);
        }

        // Legacy PolicyMode alias + explicit null optionals + malformed cases
        let legacy_policy: EntryPayload = serde_json::from_str(
            r#"{"previous":"standard","current":"dangerously_bypass_all","kind":"policy_mode_changed"}"#,
        )
        .unwrap();
        assert_eq!(
            legacy_policy,
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::Yolo,
            }
        );

        let null_optionals: EntryPayload = serde_json::from_str(
            r#"{"kind":"session_created","model":"m","system_prompt":"s","provider":null,"workspace_root":null,"thinking":null,"policy_mode":null}"#,
        )
        .unwrap();
        assert!(matches!(
            null_optionals,
            EntryPayload::SessionCreated {
                provider: None,
                workspace_root: None,
                thinking: None,
                policy_mode: None,
                ..
            }
        ));

        for bad in [
            "{}",
            r#"{"title":"missing kind"}"#,
            r#"{"kind":"future_event_v99"}"#,
            r#"{"kind":"session_renamed"}"#,
            r#"{"kind":"session_renamed","title":"a","title":"b"}"#,
            r#"{"kind":"session_renamed","title":"a","kind":"system_note"}"#,
            r#"{"title":"a","kind":"session_renamed","kind":"system_note"}"#,
            r#"{"kind":"tool_results","turn_id":"01900000-0000-7000-8000-000000000001","results":[],"delegated_usage":null}"#,
            "42",
        ] {
            assert!(
                serde_json::from_str::<EntryPayload>(bad).is_err(),
                "expected error for {bad}"
            );
        }

        let eof_err = serde_json::from_str::<SessionEntry>(
            r#"{"schema_version":1,"id":"01900000-0000-7000-8000-000000000001","timestamp_ms":1,"payload":{"kind":"user_message","content":[{"type":"text","text":"cut"#,
        )
        .unwrap_err();
        assert!(eof_err.is_eof());
    }

    #[test]
    #[ignore = "micro-benchmark; run with --release -- --ignored --nocapture"]
    #[allow(clippy::too_many_lines)]
    fn bench_mixed_session_entry_deserialize_and_tool_call_id_ser() {
        use std::hint::black_box;
        use std::time::Instant;

        use crate::message::{MediaSource, ToolOutputBlock};

        let mut lines = Vec::with_capacity(4_000);
        let root = SessionEntry::new(
            None,
            1_700_000_000_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "You are a coding assistant.\n".repeat(400),
                workspace_root: Some("/repo/medal".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::High)),
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        lines.push(serde_json::to_vec(&root).unwrap());
        let mut head = root.id;
        let escaped_code = "fn example(x: &str) -> Result<String, Error> {\n    println!(\"line: {x}\\t\\\\ok\");\n    Ok(x.to_owned())\n}\n".repeat(30);

        for i in 1..1_000_i64 {
            let turn = TurnId::new();
            let call_id = ToolCallId::new(format!("toolu_01BENCH_{i:06}")).unwrap();
            let user = SessionEntry::new(
                Some(head),
                1_700_000_000_000 + i * 10,
                EntryPayload::UserMessage {
                    content: vec![
                        ContentBlock::text(format!(
                            "Inspect module {i} and fix the parser\nwith \"quotes\""
                        )),
                        ContentBlock::Image {
                            media_type: "image/png".to_owned(),
                            source: MediaSource::BlobRef {
                                blob_id: "a".repeat(64),
                                byte_len: 131_072,
                                path: Some("/tmp/blobs/aa/aaaa.png".to_owned()),
                            },
                            detail: Some("high".to_owned()),
                        },
                    ],
                },
            );
            let assistant = SessionEntry::new(
                Some(user.id),
                1_700_000_000_000 + i * 10 + 1,
                EntryPayload::AssistantMessage {
                    turn_id: turn,
                    content: vec![
                        ContentBlock::Thinking {
                            text: "Analyzing call graph and checking edge cases.\n".repeat(8),
                            signature: Some("sig_opaque_token_1234567890".to_owned()),
                            redacted: false,
                        },
                        ContentBlock::ToolUse {
                            id: call_id.clone(),
                            name: "edit_file".to_owned(),
                            input: serde_json::json!({
                                "path": format!("crates/medal-store/src/mod_{i}.rs"),
                                "old_string": "let a = 1;\nlet b = 2;",
                                "new_string": "let a = 10;\nlet b = 20;",
                                "options": {"replace_all": false, "verify": true}
                            }),
                        },
                    ],
                    usage: TokenUsage {
                        input_tokens: 12_000,
                        output_tokens: 450,
                        cache_read_tokens: 80_000,
                        cache_write_tokens: 1_200,
                    },
                    stop_reason: StopReason::ToolUse,
                },
            );
            let tool_res = SessionEntry::new(
                Some(assistant.id),
                1_700_000_000_000 + i * 10 + 2,
                EntryPayload::ToolResults {
                    turn_id: turn,
                    results: vec![ContentBlock::ToolResult {
                        tool_use_id: call_id,
                        content: vec![
                            ToolOutputBlock::Text {
                                text: escaped_code.clone(),
                            },
                            ToolOutputBlock::TruncatedNotice {
                                original_bytes: 65_536,
                                kept_bytes: 16_384,
                                spill_path: Some("/tmp/spill/out.txt".to_owned()),
                            },
                        ],
                        is_error: false,
                    }],
                    delegated_usage: TokenUsage::default(),
                },
            );
            let todo = SessionEntry::new(
                Some(tool_res.id),
                1_700_000_000_000 + i * 10 + 3,
                EntryPayload::TodoListUpdated {
                    items: vec![TodoItem {
                        id: "1".to_owned(),
                        content: "Optimize parser".to_owned(),
                        status: TodoStatus::InProgress,
                    }],
                },
            );
            lines.push(serde_json::to_vec(&user).unwrap());
            lines.push(serde_json::to_vec(&assistant).unwrap());
            lines.push(serde_json::to_vec(&tool_res).unwrap());
            lines.push(serde_json::to_vec(&todo).unwrap());
            head = todo.id;
        }

        let total_bytes: usize = lines.iter().map(Vec::len).sum();
        let mut times = Vec::new();
        for run in 0..16 {
            let start = Instant::now();
            let mut decoded = Vec::with_capacity(lines.len());
            for line in &lines {
                decoded.push(serde_json::from_slice::<SessionEntry>(line).unwrap());
            }
            let elapsed = start.elapsed();
            black_box(&decoded);
            if run > 0 {
                times.push(elapsed);
            }
        }
        times.sort_unstable();
        println!(
            "mixed_entry_deserialize: entries={} bytes={} p50_us={} p95_us={}",
            lines.len(),
            total_bytes,
            times[times.len() / 2].as_micros(),
            times[(times.len() * 95) / 100].as_micros(),
        );

        let ids: Vec<ToolCallId> = (0..10_000)
            .map(|i| ToolCallId::new(format!("toolu_01SERBENCH_{i:06}")).unwrap())
            .collect();
        let mut ser_times = Vec::new();
        let mut buf = Vec::with_capacity(64);
        for run in 0..21 {
            let start = Instant::now();
            for id in &ids {
                buf.clear();
                serde_json::to_writer(&mut buf, id).unwrap();
                black_box(&buf);
            }
            let elapsed = start.elapsed();
            if run > 0 {
                ser_times.push(elapsed);
            }
        }
        ser_times.sort_unstable();
        println!(
            "tool_call_id_serialize: count={} p50_us={}",
            ids.len(),
            ser_times[ser_times.len() / 2].as_micros(),
        );
    }
}
