//! 事件溯源会话 DAG 节点模型与会话列表摘要元数据。
//!
//! # 设计要点
//! 会话历史被建模为**只追加（Append-Only）的有向无环树（DAG）**：
//! - 每条 [`SessionEntry`] 一经写入永不修改；
//! - 上下文压缩不是删除历史，而是追加一条 [`EntryPayload::CompactionCheckpoint`]；
//! - 会话分叉（Fork）只需把后续节点的 `parent_id` 指向任意历史 [`EntryId`]。

use serde::{Deserialize, Serialize};

use crate::PROTOCOL_SCHEMA_VERSION;
use crate::id::{EntryId, SessionId, ToolCallId, TurnId};
use crate::message::{ContentBlock, StopReason, TokenUsage};
use crate::policy::{ApprovalDecision, PolicyMode};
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
}
