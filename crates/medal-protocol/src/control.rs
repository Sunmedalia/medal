//! 双向控制面协议：上行 [`Command`] 指令与下行 [`AgentEvent`] 事件流。
//!
//! # 设计要点
//! 内核不直接操作终端、标准输入输出或网络套接字，而是通过这套纯数据协议与外部交互。
//! 无论上层是 CLI、TUI、HTTP/WebSocket 服务，还是父 Agent 驱动的子代理，都完全复用此协议。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::{EntryId, SessionId, ToolCallId, TurnId};
use crate::message::{ContentBlock, StopReason, TokenUsage};
use crate::policy::{ApprovalDecision, ApprovalOptions, PolicyMode};
use crate::session::TodoItem;
use crate::thinking::ThinkingConfig;
use crate::tool::CapabilityKind;

const fn default_true() -> bool {
    true
}

/// 供 `ask_user` 工具展示给用户的结构化候选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestionOption {
    /// 选项简短标签（将在回复中回传给模型）。
    pub label: String,
    /// 可选补充说明文本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// 由 `ask_user` 工具向前端发起的交互式澄清问题请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestionRequest {
    /// 向用户提出的核心问题。
    pub question: String,
    /// 可选预设选项列表（为空时直接引导自由文本输入）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<UserQuestionOption>,
    /// 是否允许用户勾选多个预设选项。
    #[serde(default)]
    pub multi_select: bool,
    /// 是否允许用户填写自定义自由文本答复（默认允许）。
    #[serde(default = "default_true")]
    pub allow_freeform: bool,
}

/// 用户针对 [`UserQuestionRequest`] 返回的澄清答复。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestionResponse {
    /// 用户选中的预设选项标签列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_options: Vec<String>,
    /// 可选自定义自由文本答复或补充说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeform_text: Option<String>,
    /// 用户是否主动跳过/取消了本次提问。
    #[serde(default)]
    pub cancelled: bool,
}

/// 调用方（CLI、TUI、Daemon 或父 Agent）发送给会话运行时的上行控制指令。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    /// 发起新一轮用户对话 Turn。
    Prompt {
        /// 用户输入内容块。
        content: Vec<ContentBlock>,
    },
    /// 在 Turn 运行中途注入插话/纠偏指令，无需粗暴重启整个会话。
    Steer {
        /// 排队等待当前 Turn 消费的纠偏内容块。
        content: Vec<ContentBlock>,
    },
    /// 优雅中断当前正在执行的 Turn（级联取消模型流、工具子进程与派生子代理）。
    Cancel,
    /// 回复一个挂起中的人工审批请求，唤醒对应工具调用。
    ApproveTool {
        /// 与 [`AgentEvent::ApprovalRequested`] 匹配的调用 ID。
        call_id: ToolCallId,
        /// 操作员的审批决议。
        decision: ApprovalDecision,
    },
    /// 回复一个挂起中的 `ask_user` 用户提问请求，唤醒对应工具调用。
    AnswerUserQuestion {
        /// 与 [`AgentEvent::UserQuestionRequested`] 匹配的调用 ID。
        call_id: ToolCallId,
        /// 用户的选择或自定义文本答复。
        response: UserQuestionResponse,
    },
    /// 运行中动态切换策略引擎的评估模式（例如切入或退出 Bypass 模式），并在会话日志留痕。
    SetPolicyMode {
        /// 目标策略模式。
        mode: PolicyMode,
    },
    /// 运行中动态切换推理思考配置（如 `/effort`）。
    SetThinking {
        /// 目标思考配置。
        thinking: ThinkingConfig,
    },
    /// 重命名当前会话标题并写入持久化日志（如 `/rename`）。
    RenameSession {
        /// 新的会话标题。
        title: String,
    },
    /// 清空当前会话内已授予的 `ApproveForSession` 工具放行记录（如 `/permissions reset`）。
    ClearSessionApprovals,
    /// 主动触发当前活跃分支的上下文压缩。
    Compact {
        /// 可选的压缩聚焦提示（例如“重点保留接口定义与报错信息”）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    /// 将活跃分支指针 `HEAD` 无损切换至任意历史节点，开启新分支。
    Fork {
        /// 作为分叉起点的历史节点 ID。
        from_entry_id: EntryId,
    },
    /// 优雅关闭会话运行时 Actor。
    Shutdown,
}

/// [`AgentEvent::Error`] 中携带的机器可读错误分类码。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// 上游 LLM 厂商网络、鉴权或 API 错误。
    Provider,
    /// 即使经过自动压缩重试后依然超出模型上下文窗口。
    ContextOverflow,
    /// 会话持久化层读写失败。
    Store,
    /// 沙箱越界拦截或沙箱初始化失败。
    Sandbox,
    /// 策略评估异常。
    Policy,
    /// 不可恢复的工具基础设施异常。
    Tool,
    /// 会话状态或指令时序非法（例如 Fork 目标节点不存在）。
    InvalidState,
    /// 操作被取消。
    Cancelled,
    /// 未预期的运行时内部错误。
    Internal,
}

/// 会话运行时向外发射的强类型事件流。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    /// 运行时初始化或从存储恢复会话完成。
    SessionReady {
        /// 当前会话 ID。
        session_id: SessionId,
        /// 活跃分支当前 `HEAD` 节点（空会话为 `None`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_entry_id: Option<EntryId>,
    },
    /// 新一轮 Turn 开始执行。
    TurnStarted {
        /// 本轮 Turn 唯一 ID。
        turn_id: TurnId,
    },
    /// 模型流式输出的增量正文片段。
    ModelTextDelta {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 增量 UTF-8 文本。
        delta: String,
    },
    /// 模型流式输出的增量思考/推理片段。
    ModelThinkingDelta {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 增量推理文本。
        delta: String,
    },
    /// 模型流式输出的工具调用参数增量片段。
    ModelToolCallDelta {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 工具调用 ID。
        call_id: ToolCallId,
        /// 工具名称（通常在该调用的首个增量事件中携带）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// 增量 JSON 参数文本片段。
        args_delta: String,
    },
    /// 策略引擎判定为 [`crate::PolicyDecision::Ask`] 时发射，通知上层暂停并征询人工确认。
    ApprovalRequested {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 待审批的工具调用 ID。
        call_id: ToolCallId,
        /// 目标工具名。
        tool_name: String,
        /// 模型提议的已解析 JSON 参数，供用户审查。
        input: Value,
        /// 工具安全能力类别。
        capability: CapabilityKind,
        /// 需要人工确认的原因说明。
        reason: String,
        /// 由执行内核统一计算出的可用审批选项与会话授权范围。
        #[serde(default)]
        options: ApprovalOptions,
    },
    /// `ask_user` 工具向人类用户发起澄清提问，等待上层通过 [`Command::AnswerUserQuestion`] 回复。
    UserQuestionRequested {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 关联工具调用 ID。
        call_id: ToolCallId,
        /// 结构化提问载荷。
        request: UserQuestionRequest,
    },
    /// 会话活跃分支上的结构化任务清单已更新（由 `todo_write` 触发）。
    TodoListUpdated {
        /// 最新任务项列表。
        items: Vec<TodoItem>,
    },
    /// 工具即将进入实际执行前发射。
    ToolStarted {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 工具调用 ID。
        call_id: ToolCallId,
        /// 工具名称。
        tool_name: String,
        /// 可选精简工具入参摘要，供富终端 TUI 展示精确工具头（向后兼容旧版协议）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
    },
    /// 长耗时工具或子代理发出的可选进度通知。
    ToolProgress {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 工具调用 ID。
        call_id: ToolCallId,
        /// 面向用户的进度消息。
        message: String,
    },
    /// 流式推理步因可恢复瞬时故障或中途断流触发自动重试前发射，通知前端丢弃该未落盘步的临时流式缓冲。
    StepRetry {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 本次即将发起的重试序号（从 1 开始）。
        attempt: u32,
        /// 配置的最大重试次数。
        max_attempts: u32,
        /// 触发重试的简明原因。
        reason: String,
        /// 本次退避等待毫秒数。
        delay_ms: u64,
    },
    /// 当前未落盘流式推理步被中止（如墙钟超时转入收尾总结）前发射，通知前端清空该步未提交的临时缓冲。
    ModelStepReset {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 触发丢弃/重置的简明原因。
        reason: String,
    },
    /// 模型因 `MaxTokens` 截断导致某个未闭合工具调用被运行时丢弃时发射，通知前端移除对应的流式工具占位。
    ModelToolCallDropped {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 被丢弃的未完整工具调用 ID。
        call_id: ToolCallId,
    },
    /// 工具执行完成（含失败或被拒绝）后发射。
    ToolFinished {
        /// 所属 Turn ID。
        turn_id: TurnId,
        /// 工具调用 ID。
        call_id: ToolCallId,
        /// 工具名称。
        tool_name: String,
        /// 是否属于模型可恢复错误。
        is_error: bool,
        /// 供终端简洁展示的单行结果预览。
        output_preview: String,
        /// 可选多行完整输出文本（受控上限裁剪），供富终端 TUI 渲染 Diff 与详情展开。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// 若超长输出被溢写到临时文件，携带其磁盘路径供详情抽屉按需懒加载。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spill_path: Option<String>,
        /// 若输出经过截断，记录原始字节数以便 UI 提示。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        original_output_bytes: Option<usize>,
    },
    /// 新的压缩检查点已持久化写入会话 DAG。
    ContextCompacted {
        /// 新写入检查点的节点 ID。
        checkpoint_id: EntryId,
        /// 该检查点覆盖到的最新历史节点 ID。
        covers_up_to: EntryId,
        /// 摘要的估算 Token 数。
        estimated_tokens: u64,
    },
    /// 运行时通过粘性微压缩折叠了陈旧大型工具输出（零额外 LLM 调用）。
    ContextPruned {
        /// 折叠覆盖到的最新历史节点 ID。
        covers_up_to: EntryId,
        /// 被折叠的大型工具输出块数量。
        pruned_count: usize,
        /// 估算节省的原始输出字节数。
        saved_bytes: usize,
    },
    /// 会话活跃分支已切换至历史分叉点。
    SessionForked {
        /// 请求的分叉源节点 ID。
        from_entry_id: EntryId,
        /// 切换后的活跃 `HEAD` 节点 ID。
        new_head_id: EntryId,
    },
    /// 运行时策略模式发生变更（含切换至/退出 Bypass 模式）。
    PolicyModeChanged {
        /// 变更前的策略模式。
        previous: PolicyMode,
        /// 变更后的当前策略模式。
        current: PolicyMode,
    },
    /// 推理思考配置发生变更。
    ThinkingChanged {
        /// 变更后的当前思考配置。
        thinking: ThinkingConfig,
    },
    /// 会话模型热切换完成。
    ModelChanged {
        /// 变更前的模型标识。
        previous: String,
        /// 变更后的模型标识。
        current: String,
    },
    /// 会话标题已更新并持久化。
    SessionRenamed {
        /// 新的会话标题。
        title: String,
    },
    ApprovalReviewed {
        turn_id: TurnId,
        call_id: ToolCallId,
        tool_name: String,
        review: Box<crate::policy::ReviewAudit>,
    },
    /// 当前会话的临时工具放行授权已清空。
    SessionApprovalsCleared {
        /// 本次清理的工具条目数量。
        cleared_count: usize,
    },
    /// 一轮 Turn 结束（正常完成、达上限或被取消）。
    TurnCompleted {
        /// 本轮 Turn ID。
        turn_id: TurnId,
        /// 本轮内所有推理步累计的 Token 消耗。
        usage: TokenUsage,
        /// 最终停止原因。
        stop_reason: StopReason,
    },
    /// 执行 Turn 或处理指令过程中发生错误。
    Error {
        /// 若错误发生在某个 Turn 内部，附带其 Turn ID。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
        /// 机器可读错误分类码。
        code: ErrorCode,
        /// 人类可读诊断信息。
        message: String,
        /// 会话是否仍保持健康，可继续接收下一条指令。
        recoverable: bool,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn command_and_event_serialize_cleanly() {
        let cmd = Command::ApproveTool {
            call_id: ToolCallId::new("call_1").unwrap(),
            decision: ApprovalDecision::ApproveForSession,
        };
        let cmd_json = serde_json::to_string(&cmd).unwrap();
        let decoded_cmd: Command = serde_json::from_str(&cmd_json).unwrap();
        assert_eq!(cmd, decoded_cmd);

        let mode_cmd = Command::SetPolicyMode {
            mode: PolicyMode::BypassApprovals,
        };
        let decoded_mode_cmd: Command =
            serde_json::from_str(&serde_json::to_string(&mode_cmd).unwrap()).unwrap();
        assert_eq!(mode_cmd, decoded_mode_cmd);

        let mode_evt = AgentEvent::PolicyModeChanged {
            previous: PolicyMode::Standard,
            current: PolicyMode::BypassApprovals,
        };
        let decoded_mode_evt: AgentEvent =
            serde_json::from_str(&serde_json::to_string(&mode_evt).unwrap()).unwrap();
        assert_eq!(mode_evt, decoded_mode_evt);

        for extra_cmd in [
            Command::SetThinking {
                thinking: ThinkingConfig::adaptive(crate::ReasoningEffort::High),
            },
            Command::RenameSession {
                title: "demo".to_owned(),
            },
            Command::ClearSessionApprovals,
        ] {
            let decoded: Command =
                serde_json::from_str(&serde_json::to_string(&extra_cmd).unwrap()).unwrap();
            assert_eq!(extra_cmd, decoded);
        }

        for extra_evt in [
            AgentEvent::ThinkingChanged {
                thinking: ThinkingConfig::disabled(),
            },
            AgentEvent::ModelChanged {
                previous: "a".to_owned(),
                current: "b".to_owned(),
            },
            AgentEvent::SessionRenamed {
                title: "new title".to_owned(),
            },
            AgentEvent::SessionApprovalsCleared { cleared_count: 2 },
            AgentEvent::ToolStarted {
                turn_id: TurnId::new(),
                call_id: ToolCallId::new("c_t").unwrap(),
                tool_name: "read_file".to_owned(),
                input: Some(json!({"path": "src/lib.rs"})),
            },
            AgentEvent::StepRetry {
                turn_id: TurnId::new(),
                attempt: 1,
                max_attempts: 5,
                reason: "stream reset".to_owned(),
                delay_ms: 500,
            },
            AgentEvent::ToolFinished {
                turn_id: TurnId::new(),
                call_id: ToolCallId::new("c_t").unwrap(),
                tool_name: "read_file".to_owned(),
                is_error: false,
                output_preview: "ok".to_owned(),
                output: Some("line 1\nline 2".to_owned()),
                spill_path: Some("/tmp/spill/c_t.txt".to_owned()),
                original_output_bytes: Some(48_000),
            },
        ] {
            let decoded: AgentEvent =
                serde_json::from_str(&serde_json::to_string(&extra_evt).unwrap()).unwrap();
            assert_eq!(extra_evt, decoded);
        }

        // 向后兼容：旧版不包含 input / output 字段的 JSON 应平滑反序列化为 None。
        let legacy_started: AgentEvent = serde_json::from_str(
            r#"{"event":"tool_started","turn_id":"01900000-0000-7000-8000-000000000001","call_id":"c1","tool_name":"read_file"}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy_started,
            AgentEvent::ToolStarted { input: None, .. }
        ));

        let legacy_finished: AgentEvent = serde_json::from_str(
            r#"{"event":"tool_finished","turn_id":"01900000-0000-7000-8000-000000000001","call_id":"c1","tool_name":"read_file","is_error":false,"output_preview":"ok"}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy_finished,
            AgentEvent::ToolFinished { output: None, .. }
        ));
    }

    #[test]
    fn user_question_and_todo_events_round_trip() {
        let req = UserQuestionRequest {
            question: "Which backend should we target?".to_owned(),
            options: vec![
                UserQuestionOption {
                    label: "SQLite".to_owned(),
                    description: Some("Local embedded".to_owned()),
                },
                UserQuestionOption {
                    label: "Postgres".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_freeform: true,
        };
        let evt = AgentEvent::UserQuestionRequested {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("ask_1").unwrap(),
            request: req,
        };
        let decoded_evt: AgentEvent =
            serde_json::from_str(&serde_json::to_string(&evt).unwrap()).unwrap();
        assert_eq!(evt, decoded_evt);

        let cmd = Command::AnswerUserQuestion {
            call_id: ToolCallId::new("ask_1").unwrap(),
            response: UserQuestionResponse {
                selected_options: vec!["SQLite".to_owned()],
                freeform_text: Some("with WAL mode".to_owned()),
                cancelled: false,
            },
        };
        let decoded_cmd: Command =
            serde_json::from_str(&serde_json::to_string(&cmd).unwrap()).unwrap();
        assert_eq!(cmd, decoded_cmd);

        let todo_evt = AgentEvent::TodoListUpdated {
            items: vec![TodoItem {
                id: "t1".to_owned(),
                content: "Write tests".to_owned(),
                status: crate::TodoStatus::Pending,
            }],
        };
        let decoded_todo: AgentEvent =
            serde_json::from_str(&serde_json::to_string(&todo_evt).unwrap()).unwrap();
        assert_eq!(todo_evt, decoded_todo);
    }

    #[test]
    fn legacy_approval_requested_defaults_options() {
        let evt = AgentEvent::ApprovalRequested {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("call_1").unwrap(),
            tool_name: "shell_exec".to_owned(),
            input: json!({ "command": "cargo test" }),
            capability: CapabilityKind::ProcessExec,
            reason: "Process execution requires approval".to_owned(),
            options: ApprovalOptions {
                session_decision: Some(ApprovalDecision::ApprovePatternForSession {
                    pattern: "cargo test *".to_owned(),
                }),
                session_scope: Some("cargo test *".to_owned()),
                allow_auto_edit: true,
            },
        };
        let evt_json = serde_json::to_string(&evt).unwrap();
        let decoded_evt: AgentEvent = serde_json::from_str(&evt_json).unwrap();
        assert_eq!(evt, decoded_evt);

        let legacy_approval: AgentEvent = serde_json::from_str(
            r#"{"event":"approval_requested","turn_id":"01900000-0000-7000-8000-000000000001","call_id":"c1","tool_name":"write_file","input":{},"capability":"fs_write","reason":"confirm"}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy_approval,
            AgentEvent::ApprovalRequested { options, .. } if options == ApprovalOptions::default()
        ));
    }
}
