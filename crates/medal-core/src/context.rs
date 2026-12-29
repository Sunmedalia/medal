//! Prompt-Cache 友好的上下文视图投影与 Token 预算控制（`Functional Core`）。
//!
//! # 设计要点
//! 将“不可变事件事实层（[`SessionState`]）”与“发送给模型的请求视图（[`ModelRequest`]）”彻底解耦：
//! - 投影总是定位当前活跃分支上最新的一条 [`EntryPayload::CompactionCheckpoint`]；
//! - 把检查点摘要作为确定性的首条合成消息，然后仅拼接 `covers_up_to` 之后的增量消息；
//! - 搭配固定的 `system_prompt` 与字典序稳定的 `tools`，保证多轮请求的前缀字节完全一致，
//!   从而最大化命中 Anthropic / OpenAI 的 Prompt Cache。

use std::collections::HashMap;

use medal_protocol::{
    ContentBlock, EntryId, EntryPayload, Message, Role, ToolCallId, ToolOutputBlock, ToolSpec,
};

use crate::error::{CoreError, StateError};
use crate::ports::{CacheTtl, ModelRequest, ThinkingConfig};
use crate::state::SessionState;
use crate::tool::ToolRegistry;

/// 控制上下文容量与自动压缩触发时机的 Token 预算配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    /// 模型总上下文窗口大小（Token）。
    pub context_window: u64,
    /// 为模型本步回复预留的输出 Token 空间。
    pub reserve_output_tokens: u64,
    /// 主动触发压缩的阈值百分比（`1..=99`，默认 `80`）。
    ///
    /// 设计意图：使用 `u8` 整数百分比而非 `f32`，彻底避免浮点舍入不确定性并天然实现 `Eq`。
    pub compaction_threshold_percent: u8,
    /// 可选绝对 Token 触发上限，优先级低于窗口剩余空间保护，用于把主动压缩控制在阶梯计费拐点之前
    /// （例如 GPT-6.3 Astra 的 `272K` 长上下文翻倍计费阈值前）。
    pub max_compaction_trigger_tokens: Option<u64>,
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self {
            context_window: 200_000,
            reserve_output_tokens: 8_192,
            compaction_threshold_percent: 80,
            max_compaction_trigger_tokens: None,
        }
    }
}

impl ContextBudget {
    /// 扣除预留输出空间后，输入 Prompt 可用的最大有效 Token 上限。
    pub const fn effective_input_limit(&self) -> u64 {
        self.context_window
            .saturating_sub(self.reserve_output_tokens)
    }

    /// 建议触发主动上下文压缩的 Token 警戒线。
    pub fn compaction_trigger_tokens(&self) -> u64 {
        let pct = u64::from(self.compaction_threshold_percent.clamp(1, 99));
        let pct_trigger = self.effective_input_limit().saturating_mul(pct) / 100;
        self.max_compaction_trigger_tokens
            .map_or(pct_trigger, |cap| pct_trigger.min(cap))
    }

    /// 判断估算输入 Token 是否已达到主动压缩阈值。
    pub fn should_compact(&self, estimated_tokens: u64) -> bool {
        let trigger = self.compaction_trigger_tokens();
        trigger > 0 && estimated_tokens >= trigger
    }
}

/// 可插拔的 Token 估算端口（默认提供轻量启发式估算，未来可替换为精确 BPE Tokenizer）。
pub trait TokenEstimator: Send + Sync {
    /// 估算整份 [`ModelRequest`]（含系统提示词、工具定义与全部消息）的输入 Token 数。
    fn estimate_request(&self, request: &ModelRequest) -> u64;

    /// 估算任意 UTF-8 字符串的 Token 数。
    fn estimate_text(&self, text: &str) -> u64;
}

/// 零依赖、保守倾向的快速启发式 Token 估算器，同时兼顾英文 ASCII 与中文等 CJK 文本。
///
/// 采用偏保守系数（约 `4 ASCII 字符 / token`、`1.5 非 ASCII 字符 / token`），确保在触及
/// 上游硬上限之前提前安全触发压缩，同时不引入庞大词表依赖。
#[derive(Debug, Clone, Copy, Default)]
pub struct HeuristicTokenEstimator;

impl TokenEstimator for HeuristicTokenEstimator {
    fn estimate_text(&self, text: &str) -> u64 {
        let mut ascii_chars: u64 = 0;
        let mut non_ascii_chars: u64 = 0;
        for ch in text.chars() {
            if ch.is_ascii() {
                ascii_chars = ascii_chars.saturating_add(1);
            } else {
                non_ascii_chars = non_ascii_chars.saturating_add(1);
            }
        }
        // 向上取整估算：ceil(ascii / 4) + ceil(non_ascii * 2 / 3)
        let ascii_tokens = ascii_chars.saturating_add(3) / 4;
        let non_ascii_tokens = non_ascii_chars.saturating_mul(2).saturating_add(2) / 3;
        ascii_tokens.saturating_add(non_ascii_tokens)
    }

    fn estimate_request(&self, request: &ModelRequest) -> u64 {
        let mut total = self
            .estimate_text(&request.system_prompt)
            .saturating_add(16);

        for tool in &request.tools {
            total = total.saturating_add(self.estimate_tool_spec(tool));
        }

        for msg in &request.messages {
            // 每条消息角色/结构包装的固定 Token 开销
            total = total.saturating_add(6);
            for block in &msg.content {
                total = total.saturating_add(self.estimate_block(block));
            }
        }

        total
    }
}

impl HeuristicTokenEstimator {
    fn estimate_json_value(self, value: &serde_json::Value) -> u64 {
        match value {
            serde_json::Value::Null | serde_json::Value::Bool(_) => 1,
            serde_json::Value::Number(num) => {
                if let Some(u) = num.as_u64() {
                    let digits = u.checked_ilog10().map_or(1, |d| u64::from(d) + 1);
                    digits.saturating_add(3) / 4
                } else if let Some(i) = num.as_i64() {
                    let digits = i
                        .unsigned_abs()
                        .checked_ilog10()
                        .map_or(1, |d| u64::from(d) + 1)
                        .saturating_add(u64::from(i < 0));
                    digits.saturating_add(3) / 4
                } else {
                    2
                }
            }
            serde_json::Value::String(s) => self.estimate_text(s).saturating_add(1),
            serde_json::Value::Array(arr) => {
                let mut sum: u64 = 1;
                for item in arr {
                    sum = sum
                        .saturating_add(self.estimate_json_value(item))
                        .saturating_add(1);
                }
                sum
            }
            serde_json::Value::Object(map) => {
                let mut sum: u64 = 1;
                for (k, v) in map {
                    sum = sum
                        .saturating_add(self.estimate_text(k))
                        .saturating_add(self.estimate_json_value(v))
                        .saturating_add(2);
                }
                sum
            }
        }
    }

    fn estimate_tool_spec(self, spec: &ToolSpec) -> u64 {
        self.estimate_text(&spec.name)
            .saturating_add(self.estimate_text(&spec.description))
            .saturating_add(self.estimate_json_value(&spec.input_schema))
            .saturating_add(16)
    }

    fn estimate_block(self, block: &ContentBlock) -> u64 {
        match block {
            ContentBlock::Text { text } => self.estimate_text(text),
            ContentBlock::Thinking { text, .. } => self.estimate_text(text).saturating_add(8),
            ContentBlock::ToolUse { name, input, .. } => self
                .estimate_text(name)
                .saturating_add(self.estimate_json_value(input))
                .saturating_add(12),
            ContentBlock::ToolResult { content, .. } => {
                let mut sum: u64 = 8;
                for item in content {
                    match item {
                        ToolOutputBlock::Text { text } => {
                            sum = sum.saturating_add(self.estimate_text(text));
                        }
                        ToolOutputBlock::TruncatedNotice { spill_path, .. } => {
                            let path_tokens =
                                spill_path.as_deref().map_or(0, |p| self.estimate_text(p));
                            sum = sum.saturating_add(20).saturating_add(path_tokens);
                        }
                        _ => {}
                    }
                }
                sum
            }
            _ => 0,
        }
    }
}

/// 投影阶段附加的模型生成参数与可选覆盖项。
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectionConfig {
    /// 可选模型覆盖（为 `None` 时回退到 `SessionState::model()`）。
    pub model_override: Option<String>,
    /// 可选系统提示词覆盖（为 `None` 时回退到 `SessionState::system_prompt()`）。
    pub system_prompt_override: Option<String>,
    /// 仅追加到本次投影的系统指令，不改写会话根节点。
    pub system_prompt_suffix: Option<String>,
    /// 单步最大生成 Token 数。
    pub max_tokens: u32,
    /// 可选采样温度。
    pub temperature: Option<f32>,
    /// 思考/推理配置。
    pub thinking: ThinkingConfig,
    /// 是否向支持的厂商发出 Prompt Cache 标记提示。
    pub enable_prompt_cache: bool,
    /// 期望的 Prompt Cache 保留窗口。
    pub cache_ttl: CacheTtl,
    /// 可选显式缓存路由键（若为 `None` 且开启缓存，则由会话 ID 确定性派生）。
    pub cache_key: Option<String>,
}

impl Default for ProjectionConfig {
    fn default() -> Self {
        Self {
            model_override: None,
            system_prompt_override: None,
            system_prompt_suffix: None,
            max_tokens: 8_192,
            temperature: None,
            thinking: ThinkingConfig::default(),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        }
    }
}

/// 上下文投影产物：包含可直接发往模型的 [`ModelRequest`] 与预算诊断信息。
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedContext {
    /// Prompt-Cache 稳定的标准模型请求。
    pub request: ModelRequest,
    /// 本请求估算的输入 Token 总量。
    pub estimated_tokens: u64,
    /// 若已触及 [`ContextBudget::compaction_trigger_tokens`] 则为 `true`，提示运行时提前压缩。
    pub needs_compaction: bool,
    /// 本次投影锚定的最新压缩检查点 ID（若尚未压缩过则为 `None`）。
    pub checkpoint_id: Option<EntryId>,
    /// 投影后的对话消息条数（不含 `system_prompt`）。
    pub message_count: usize,
}

/// 面向 `/context` 诊断视图的上下文预算分项明细（各项之和恒等于 `total_estimated_tokens`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextBreakdown {
    /// 系统提示词（含基础消息框架开销）估算 Token 数。
    pub system_prompt_tokens: u64,
    /// 注册表全部工具规格（名称、描述、JSON Schema）估算 Token 数。
    pub tools_tokens: u64,
    /// 最新压缩检查点合成摘要估算 Token 数（未压缩过则为 0）。
    pub compaction_summary_tokens: u64,
    /// 活跃对话消息增量估算 Token 数。
    pub messages_tokens: u64,
    /// 本轮模型请求的总估算输入 Token 数。
    pub total_estimated_tokens: u64,
    /// 当前模型总上下文窗口上限。
    pub context_window: u64,
    /// 扣除输出预留后的有效输入上限。
    pub effective_input_limit: u64,
    /// 主动压缩触发阈值 Token 数。
    pub compaction_trigger_tokens: u64,
    /// 当前总输入占整个上下文窗口的百分比（`0..=100`）。
    pub utilization_percent: u8,
    /// 是否已达到主动压缩触发线。
    pub needs_compaction: bool,
    /// 本次投影锚定的最新压缩检查点 ID。
    pub checkpoint_id: Option<EntryId>,
    /// 投影后发往模型的消息条数。
    pub active_message_count: usize,
    /// 活跃分支在会话 DAG 中的条目总数。
    pub active_entry_count: usize,
    /// 整个会话 DAG（含历史分叉分支）累计条目总数。
    pub total_dag_entries: usize,
}

/// 纯函数无状态上下文投影器：将 [`SessionState`] + [`ToolRegistry`] 映射为 [`ProjectedContext`]。
#[derive(Debug, Clone, Copy, Default)]
pub struct ContextProjector;

impl ContextProjector {
    /// 将 `state` 的当前活跃分支确定性地投影为 [`ProjectedContext`]。
    ///
    /// # 投影规则（兼顾全量压缩与滑动尾部压缩）
    /// 1. 在活跃分支上倒序查找最新的一条 [`EntryPayload::CompactionCheckpoint`]；
    /// 2. 若找到，则将摘要作为首条确定性合成消息，并跳过 `covers_up_to` 及之前的全部旧条目，
    ///    仅把 `covers_up_to` 之后的消息型条目顺序拼装；
    /// 3. 审计类事件（如 `ApprovalRecorded`、`SystemNote`）自动过滤，不污染模型上下文。
    pub fn project(
        state: &SessionState,
        tools: &ToolRegistry,
        budget: &ContextBudget,
        estimator: &dyn TokenEstimator,
        config: &ProjectionConfig,
    ) -> Result<ProjectedContext, CoreError> {
        let branch = state.active_branch()?;
        if branch.is_empty() {
            return Err(CoreError::State(StateError::EmptySession));
        }

        let model = config
            .model_override
            .clone()
            .or_else(|| state.model().map(str::to_owned))
            .ok_or_else(|| CoreError::Config {
                message: "session has no configured model".to_owned(),
            })?;

        let mut system_prompt = config
            .system_prompt_override
            .clone()
            .or_else(|| state.system_prompt().map(str::to_owned))
            .unwrap_or_default();

        if let Some(extra) = config
            .system_prompt_suffix
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !system_prompt.is_empty() {
                system_prompt.push_str("\n\n");
            }
            system_prompt.push_str(extra);
        }

        // 在活跃分支上定位最新的压缩检查点
        let latest_cp = branch.iter().enumerate().rev().find_map(|(idx, entry)| {
            if let EntryPayload::CompactionCheckpoint {
                summary,
                covers_up_to,
                ..
            } = &entry.payload
            {
                Some((idx, entry.id, summary.as_str(), *covers_up_to))
            } else {
                None
            }
        });

        let mut messages = Vec::new();
        let (start_idx, checkpoint_id) = match latest_cp {
            Some((cp_idx, cp_id, summary, covers_up_to)) => {
                messages.push(Message::user_text(format!(
                    "[Conversation Summary — prior context compacted]\n{summary}"
                )));
                // 设计意图：从 covers_up_to 的下一条开始投影，同时兼容“全量压缩”与“保留近期若干轮原样”两种策略。
                let after_covered = branch
                    .iter()
                    .position(|e| e.id == covers_up_to)
                    .map_or(cp_idx + 1, |pos| pos + 1);
                (after_covered, Some(cp_id))
            }
            None => (0, None),
        };

        for entry in branch.iter().skip(start_idx) {
            match &entry.payload {
                EntryPayload::UserMessage { content } => {
                    append_tool_results(&mut messages, Vec::new());
                    messages.push(Message::new(Role::User, content.clone()));
                }
                EntryPayload::AssistantMessage { content, .. } => {
                    append_tool_results(&mut messages, Vec::new());
                    messages.push(Message::new(Role::Assistant, content.clone()));
                }
                EntryPayload::ToolResults { results, .. } => {
                    append_tool_results(&mut messages, results.clone());
                }
                _ => {}
            }
        }

        append_tool_results(&mut messages, Vec::new());
        let message_count = messages.len();
        let cache_key = if config.enable_prompt_cache {
            config
                .cache_key
                .clone()
                .or_else(|| Some(format!("medal-session-{}", state.session_id())))
        } else {
            None
        };

        let request = ModelRequest {
            model,
            system_prompt,
            messages,
            tools: tools.specs(),
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            thinking: config.thinking.clone(),
            enable_prompt_cache: config.enable_prompt_cache,
            cache_ttl: config.cache_ttl,
            cache_key,
        };

        let estimated_tokens = estimator.estimate_request(&request);
        let needs_compaction = budget.should_compact(estimated_tokens);

        Ok(ProjectedContext {
            request,
            estimated_tokens,
            needs_compaction,
            checkpoint_id,
            message_count,
        })
    }

    /// 测量并拆解当前活跃分支上下文各组成部分的 Token 占比（用于 `/context` 与运行快照）。
    pub fn inspect(
        state: &SessionState,
        tools: &ToolRegistry,
        budget: &ContextBudget,
        estimator: &dyn TokenEstimator,
        config: &ProjectionConfig,
    ) -> Result<ContextBreakdown, CoreError> {
        let projected = Self::project(state, tools, budget, estimator, config)?;
        let active_entry_count = state.active_branch()?.len();

        let empty_req = ModelRequest {
            tools: Vec::new(),
            messages: Vec::new(),
            ..projected.request.clone()
        };
        let system_prompt_tokens = estimator.estimate_request(&empty_req);

        let with_tools_req = ModelRequest {
            messages: Vec::new(),
            ..projected.request.clone()
        };
        let tools_tokens = estimator
            .estimate_request(&with_tools_req)
            .saturating_sub(system_prompt_tokens);

        let compaction_summary_tokens =
            if projected.checkpoint_id.is_some() && !projected.request.messages.is_empty() {
                let with_summary_req = ModelRequest {
                    messages: projected.request.messages[..1].to_vec(),
                    ..projected.request.clone()
                };
                estimator
                    .estimate_request(&with_summary_req)
                    .saturating_sub(system_prompt_tokens.saturating_add(tools_tokens))
            } else {
                0
            };

        let messages_tokens = projected.estimated_tokens.saturating_sub(
            system_prompt_tokens
                .saturating_add(tools_tokens)
                .saturating_add(compaction_summary_tokens),
        );

        let utilization_percent = u8::try_from(
            projected
                .estimated_tokens
                .saturating_mul(100)
                .checked_div(budget.context_window)
                .unwrap_or(0)
                .min(100),
        )
        .unwrap_or(100);

        Ok(ContextBreakdown {
            system_prompt_tokens,
            tools_tokens,
            compaction_summary_tokens,
            messages_tokens,
            total_estimated_tokens: projected.estimated_tokens,
            context_window: budget.context_window,
            effective_input_limit: budget.effective_input_limit(),
            compaction_trigger_tokens: budget.compaction_trigger_tokens(),
            utilization_percent,
            needs_compaction: projected.needs_compaction,
            checkpoint_id: projected.checkpoint_id,
            active_message_count: projected.message_count,
            active_entry_count,
            total_dag_entries: state.len(),
        })
    }
}

// 旧版取消、进程意外退出或恰好在 ToolUse 处分叉时可能缺失或孤立结果。
// 仅在投影视图中按紧邻 Assistant 的 ToolUse 顺序补齐/过滤，绝不重放工具或发送无主 Role::Tool。
fn append_tool_results(messages: &mut Vec<Message>, results: Vec<ContentBlock>) {
    let Some(previous) = messages.last().filter(|msg| msg.role == Role::Assistant) else {
        return;
    };

    let expected_ids: Vec<&ToolCallId> = previous
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id),
            _ => None,
        })
        .collect();

    if expected_ids.is_empty() {
        return;
    }

    let mut by_id: HashMap<ToolCallId, ContentBlock> = HashMap::with_capacity(results.len());
    for block in results {
        if let ContentBlock::ToolResult {
            ref tool_use_id, ..
        } = block
        {
            by_id.entry(tool_use_id.clone()).or_insert(block);
        }
    }

    let mut ordered_results = Vec::with_capacity(expected_ids.len());
    for id in expected_ids {
        if let Some(matched) = by_id.remove(id) {
            ordered_results.push(matched);
        } else {
            ordered_results.push(ContentBlock::tool_result_text(
                id.clone(),
                "Tool result missing after interruption. Verify side effects before retrying.",
                true,
            ));
        }
    }

    messages.push(Message::tool_results(ordered_results));
}

#[cfg(test)]
mod tests {
    use medal_protocol::{SessionEntry, SessionId, StopReason, TokenUsage, TurnId};

    use super::*;

    #[test]
    fn projection_repairs_interrupted_history_without_replaying_or_rewriting() {
        let mut state = SessionState::new(SessionId::new());
        let id = medal_protocol::ToolCallId::new("lost").unwrap();
        for payload in [
            EntryPayload::SessionCreated {
                model: "mock".into(),
                system_prompt: String::new(),
                workspace_root: None,
            },
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("first")],
            },
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::ToolUse {
                    id: id.clone(),
                    name: "write_file".into(),
                    input: serde_json::json!({}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("next")],
            },
        ] {
            state
                .apply(SessionEntry::new(state.head(), 0, payload))
                .unwrap();
        }
        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        let messages = projected.request.messages;
        assert_eq!(messages[2].role, Role::Tool);
        assert!(matches!(&messages[2].content[..],
            [ContentBlock::ToolResult {tool_use_id, is_error: true, ..}] if *tool_use_id == id));
        assert_eq!(messages[3], Message::user_text("next"));
        assert_eq!(state.len(), 4);
    }

    #[test]
    fn projection_starts_from_latest_compaction_checkpoint_with_stable_prefix() {
        let mut state = SessionState::new(SessionId::new());
        let e1 = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-4".to_owned(),
                system_prompt: "You are medal.".to_owned(),
                workspace_root: None,
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            200,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("old question")],
            },
        );
        let e3 = SessionEntry::new(
            Some(e2.id),
            300,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("old answer")],
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
        );
        let e4 = SessionEntry::new(
            Some(e3.id),
            400,
            EntryPayload::CompactionCheckpoint {
                summary: "User asked old question and got old answer.".to_owned(),
                covers_up_to: e3.id,
                original_entry_count: 2,
                estimated_tokens: 15,
            },
        );
        let e5 = SessionEntry::new(
            Some(e4.id),
            500,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("follow-up")],
            },
        );

        for entry in [&e1, &e2, &e3, &e4, &e5] {
            state.apply(entry.clone()).unwrap();
        }

        let tools = ToolRegistry::new();
        let budget = ContextBudget::default();
        let projected = ContextProjector::project(
            &state,
            &tools,
            &budget,
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();

        assert_eq!(projected.checkpoint_id, Some(e4.id));
        assert_eq!(projected.message_count, 2);
        assert_eq!(projected.request.messages[0].role, Role::User);
        assert!(matches!(
            &projected.request.messages[0].content[0],
            ContentBlock::Text { text } if text.contains("old question")
        ));
        assert_eq!(
            projected.request.messages[1],
            Message::user_text("follow-up")
        );
        assert!(!projected.needs_compaction);
    }

    #[test]
    fn budget_triggers_compaction_when_threshold_exceeded() {
        let mut state = SessionState::new(SessionId::new());
        let e1 = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "test-model".to_owned(),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            200,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("a".repeat(2_000))],
            },
        );
        state.apply(e1).unwrap();
        state.apply(e2).unwrap();

        let tight_budget = ContextBudget {
            context_window: 500,
            reserve_output_tokens: 100,
            compaction_threshold_percent: 80, // 有效上限 400 的 80% = 320 Token 触发
            max_compaction_trigger_tokens: None,
        };

        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &tight_budget,
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();

        assert!(projected.estimated_tokens > 320);
        assert!(projected.needs_compaction);
    }

    #[test]
    fn budget_cap_and_projection_cache_key_defaults() {
        let budget = ContextBudget {
            context_window: 1_050_000,
            reserve_output_tokens: 32_000,
            compaction_threshold_percent: 80,
            max_compaction_trigger_tokens: Some(240_000),
        };
        assert_eq!(budget.compaction_trigger_tokens(), 240_000);
        assert!(budget.should_compact(240_000));
        assert!(!budget.should_compact(239_999));

        let sid = SessionId::new();
        let mut state = SessionState::new(sid);
        state
            .apply(SessionEntry::new(
                None,
                100,
                EntryPayload::SessionCreated {
                    model: "gpt-6.3-astra".to_owned(),
                    system_prompt: "sys".to_owned(),
                    workspace_root: None,
                },
            ))
            .unwrap();

        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &budget,
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        assert_eq!(
            projected.request.cache_key.as_deref(),
            Some(format!("medal-session-{sid}").as_str())
        );
    }

    #[test]
    fn projection_drops_orphan_tool_results_and_aligns_partial_results() {
        let mut state = SessionState::new(SessionId::new());
        let id_a = medal_protocol::ToolCallId::new("t_a").unwrap();
        let id_b = medal_protocol::ToolCallId::new("t_b").unwrap();
        let orphan_id = medal_protocol::ToolCallId::new("orphan").unwrap();

        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "mock".into(),
                system_prompt: String::new(),
                workspace_root: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("old")],
            },
        );
        let cp = SessionEntry::new(
            Some(u1.id),
            30,
            EntryPayload::CompactionCheckpoint {
                summary: "sum".into(),
                covers_up_to: u1.id,
                original_entry_count: 1,
                estimated_tokens: 4,
            },
        );
        // 检查点之后的孤立 ToolResults（前序为合成 User 摘要而非 ToolUse）应被过滤
        let orphan_tr = SessionEntry::new(
            Some(cp.id),
            40,
            EntryPayload::ToolResults {
                turn_id: TurnId::new(),
                results: vec![ContentBlock::tool_result_text(orphan_id, "stale", false)],
            },
        );
        let a1 = SessionEntry::new(
            Some(orphan_tr.id),
            50,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![
                    ContentBlock::ToolUse {
                        id: id_a.clone(),
                        name: "read".into(),
                        input: serde_json::json!({ "n": 42, "arr": [true, null] }),
                    },
                    ContentBlock::ToolUse {
                        id: id_b.clone(),
                        name: "read".into(),
                        input: serde_json::json!({}),
                    },
                ],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        // 仅包含乱序/重复的 t_b 结果，缺失 t_a
        let partial_tr = SessionEntry::new(
            Some(a1.id),
            60,
            EntryPayload::ToolResults {
                turn_id: TurnId::new(),
                results: vec![
                    ContentBlock::tool_result_text(id_b.clone(), "ok_b", false),
                    ContentBlock::tool_result_text(id_b.clone(), "dup_b", false),
                ],
            },
        );

        for e in [root, u1, cp, orphan_tr, a1, partial_tr] {
            state.apply(e).unwrap();
        }

        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget {
                context_window: 100,
                reserve_output_tokens: 100,
                compaction_threshold_percent: 80,
                max_compaction_trigger_tokens: None,
            },
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();

        // 零有效上限下不应误触发压缩
        assert!(!projected.needs_compaction);
        // 仅保留 Summary + Assistant + 对齐后的 ToolResults（孤立项被丢弃）
        assert_eq!(projected.request.messages.len(), 3);
        assert_eq!(projected.request.messages[2].role, Role::Tool);
        assert_eq!(projected.request.messages[2].content.len(), 2);
        assert!(matches!(
            &projected.request.messages[2].content[0],
            ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if *tool_use_id == id_a
        ));
        assert!(matches!(
            &projected.request.messages[2].content[1],
            ContentBlock::ToolResult { tool_use_id, is_error: false, .. } if *tool_use_id == id_b
        ));
    }

    #[test]
    fn context_inspect_breakdown_sums_to_total_estimated_tokens() {
        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                system_prompt: "You are medal.".to_owned(),
                workspace_root: Some("/tmp/repo".to_owned()),
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("first turn")],
            },
        );
        let cp = SessionEntry::new(
            Some(u1.id),
            300,
            EntryPayload::CompactionCheckpoint {
                summary: "Compacted first turn.".to_owned(),
                covers_up_to: u1.id,
                original_entry_count: 1,
                estimated_tokens: 10,
            },
        );
        let u2 = SessionEntry::new(
            Some(cp.id),
            400,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("follow up prompt")],
            },
        );
        for e in [root, u1, cp, u2] {
            state.apply(e).unwrap();
        }

        let breakdown = ContextProjector::inspect(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();

        assert_eq!(
            breakdown.system_prompt_tokens
                + breakdown.tools_tokens
                + breakdown.compaction_summary_tokens
                + breakdown.messages_tokens,
            breakdown.total_estimated_tokens
        );
        assert!(breakdown.compaction_summary_tokens > 0);
        assert!(breakdown.messages_tokens > 0);
        assert_eq!(breakdown.active_message_count, 2);
        assert_eq!(breakdown.active_entry_count, 4);
        assert_eq!(breakdown.total_dag_entries, 4);
    }
}
