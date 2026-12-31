//! Prompt-Cache 友好的上下文视图投影与 Token 预算控制（`Functional Core`）。
//!
//! # 设计要点
//! 将“不可变事件事实层（[`SessionState`]）”与“发送给模型的请求视图（[`ModelRequest`]）”彻底解耦：
//! - 投影总是定位当前活跃分支上最新的一条 [`EntryPayload::CompactionCheckpoint`]；
//! - 把检查点摘要作为确定性的首条合成消息，然后仅拼接 `covers_up_to` 之后的增量消息；
//! - 搭配固定的 `system_prompt` 与字典序稳定的 `tools`，保证多轮请求的前缀字节完全一致，
//!   从而最大化命中 Anthropic / OpenAI 的 Prompt Cache。

mod micro_compact;
mod projection;
mod tokens;

#[cfg(test)]
mod tests;

use std::collections::HashMap;

use medal_protocol::{EntryId, EntryPayload, Message, Role, ToolCallId};

use crate::error::{CoreError, StateError};
use crate::ports::{CacheTtl, ModelRequest, ThinkingConfig};
use crate::state::SessionState;
use crate::tool::ToolRegistry;

#[cfg(test)]
use micro_compact::MICRO_COMPACT_MIN_SAVED_BYTES;
pub(crate) use micro_compact::{
    find_active_prune_watermark, plan_emergency_tail_prune, plan_micro_compaction,
};
use micro_compact::{prune_tool_result_blocks, record_tool_call_hints};
use projection::{
    append_tool_results, build_compaction_summary_message, find_active_checkpoint_start,
    find_latest_todos_in_slice, inject_trailing_user_reminder, push_assistant_message,
    resolve_usage_anchor_min_idx,
};
pub(crate) use projection::{
    format_todos_summary, project_messages_slice, resolve_effective_system_prompt,
};
pub use tokens::{ContextBudget, HeuristicTokenEstimator, TokenEstimateSource, TokenEstimator};
use tokens::{estimate_prefix_breakdown, estimate_request_with_anchor};

/// 投影阶段附加的模型生成参数与可选覆盖项。
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectionConfig {
    /// 可选模型覆盖（为 `None` 时回退到 `SessionState::model()`）。
    pub model_override: Option<String>,
    /// 可选系统提示词覆盖（为 `None` 时回退到 `SessionState::system_prompt()`）。
    pub system_prompt_override: Option<String>,
    /// 仅追加到本次投影的系统指令，不改写会话根节点。
    pub system_prompt_suffix: Option<String>,
    /// 注入到尾部投影用户消息的 `<system_reminder>` 提示（用于 `/plan` 等瞬态模式指令，保持 `system_prompt` 字节稳定不击穿 Prompt Cache）。
    pub trailing_user_reminder: Option<String>,
    /// 可选历史用量锚点失效边界：仅允许严格晚于此节点 ID 的 `AssistantMessage.usage` 作为估算锚点。
    pub usage_anchor_after: Option<EntryId>,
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
            trailing_user_reminder: None,
            usage_anchor_after: None,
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
    /// 本请求估算的输入 Token 总量（存在有效厂商锚点时已按真实用量校准）。
    pub estimated_tokens: u64,
    /// 本次估算是否采用厂商真实用量锚点校准。
    pub estimate_source: TokenEstimateSource,
    /// 若已触及 [`ContextBudget::compaction_trigger_tokens`] 则为 `true`，提示运行时提前压缩。
    pub needs_compaction: bool,
    /// 本次投影锚定的最新压缩检查点 ID（若尚未压缩过则为 `None`）。
    pub checkpoint_id: Option<EntryId>,
    /// 本次投影锚定的最新粘性微压缩水位 ID（若尚未裁剪过则为 `None`）。
    pub pruned_up_to: Option<EntryId>,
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
    /// 本次估算的来源（启发式或厂商真实用量锚点校准）。
    pub estimate_source: TokenEstimateSource,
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

/// 粘性微压缩计划（由纯函数 [`plan_micro_compaction`] 计算）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MicroCompactionPlan {
    pub(crate) covers_up_to: EntryId,
    pub(crate) pruned_count: usize,
    pub(crate) saved_bytes: usize,
}

/// 纯函数无状态上下文投影器：将 [`SessionState`] + [`ToolRegistry`] 映射为 [`ProjectedContext`]。
#[derive(Debug, Clone, Copy, Default)]
pub struct ContextProjector;

impl ContextProjector {
    /// 将 `state` 的当前活跃分支确定性地投影为 [`ProjectedContext`]。
    ///
    /// # 投影规则（兼顾全量压缩、滑动尾部压缩与粘性微压缩）
    /// 1. 在活跃分支上倒序查找最新的一条 [`EntryPayload::CompactionCheckpoint`]；
    /// 2. 若找到，则将摘要作为首条确定性合成消息，并跳过 `covers_up_to` 及之前的全部旧条目；
    /// 3. 若活跃后缀中存在粘性 [`EntryPayload::ToolResultsPruned`] 水位，将截至其 `covers_up_to`
    ///    的大型旧工具输出（`> 2 KiB`）稳定折叠为保留工具名/目标参数/落盘路径的精炼占位符；
    /// 4. 若活跃后缀中存在有效厂商 `TokenUsage` 锚点，按真实输入用量叠加增量校准总估算 Token。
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

        let system_prompt = resolve_effective_system_prompt(state, config);

        let (start_idx, checkpoint_id, summary_text) = find_active_checkpoint_start(&branch);
        let (prune_end_idx, pruned_up_to) = find_active_prune_watermark(&branch, start_idx);
        let anchor_min_idx = resolve_usage_anchor_min_idx(&branch, config);

        let mut messages = Vec::new();
        if let Some(summary) = summary_text {
            let compacted_todos = find_latest_todos_in_slice(&branch[..start_idx]);
            messages.push(build_compaction_summary_message(summary, compacted_todos));
        }

        let mut tool_call_hints: HashMap<ToolCallId, String> = HashMap::new();
        let mut usage_anchor: Option<(usize, u64)> = None;

        for (idx, entry) in branch.iter().enumerate().skip(start_idx) {
            match &entry.payload {
                EntryPayload::UserMessage { content } => {
                    append_tool_results(&mut messages, Vec::new());
                    messages.push(Message::new(Role::User, content.clone()));
                }
                EntryPayload::AssistantMessage { content, usage, .. } => {
                    append_tool_results(&mut messages, Vec::new());
                    if prune_end_idx.is_some_and(|end| idx <= end) {
                        record_tool_call_hints(content, &mut tool_call_hints);
                    }
                    let msg_idx = push_assistant_message(&mut messages, content.clone());
                    let actual_input = usage.total_input_tokens();
                    if actual_input > 0 && anchor_min_idx.is_none_or(|min_idx| idx > min_idx) {
                        usage_anchor = Some((msg_idx, actual_input));
                    }
                }
                EntryPayload::ToolResults { results, .. } => {
                    let effective_results = if prune_end_idx.is_some_and(|end| idx <= end) {
                        prune_tool_result_blocks(results, &tool_call_hints)
                    } else {
                        results.clone()
                    };
                    append_tool_results(&mut messages, effective_results);
                }
                EntryPayload::ModelChanged { .. }
                | EntryPayload::ModelAndPolicyChanged { .. }
                | EntryPayload::ToolResultsPruned { .. }
                | EntryPayload::CompactionCheckpoint { .. }
                | EntryPayload::ThinkingChanged { .. }
                | EntryPayload::PolicyModeChanged { .. } => {
                    // 模型/思考/策略模式切换、微压缩水位推进或检查点落盘均会改变上下文开销，丢弃旧锚点
                    usage_anchor = None;
                }
                _ => {}
            }
        }

        if state
            .thinking()
            .is_some_and(|saved| *saved != config.thinking)
        {
            usage_anchor = None;
        }

        append_tool_results(&mut messages, Vec::new());
        inject_trailing_user_reminder(&mut messages, config.trailing_user_reminder.as_deref());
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

        let (estimated_tokens, estimate_source) =
            estimate_request_with_anchor(&request, usage_anchor, estimator);
        let needs_compaction = budget.should_compact(estimated_tokens);

        Ok(ProjectedContext {
            request,
            estimated_tokens,
            estimate_source,
            needs_compaction,
            checkpoint_id,
            pruned_up_to,
            message_count,
        })
    }

    /// 测量并拆解当前活跃分支上下文各组成部分的 Token 占比（单趟免深拷贝，严格保持分项之和恒等于总量）。
    pub fn inspect(
        state: &SessionState,
        tools: &ToolRegistry,
        budget: &ContextBudget,
        estimator: &dyn TokenEstimator,
        config: &ProjectionConfig,
    ) -> Result<ContextBreakdown, CoreError> {
        let projected = Self::project(state, tools, budget, estimator, config)?;
        let active_entry_count = state.active_len();

        let (raw_sys, raw_tools, raw_summary) = estimate_prefix_breakdown(
            &projected.request,
            projected.checkpoint_id.is_some(),
            estimator,
        );

        // 在锚点校准下总估算可能略低于原始启发式前缀之和，按序钳位确保恒等式恒成立
        let total = projected.estimated_tokens;
        let system_prompt_tokens = raw_sys.min(total);
        let rem_after_sys = total.saturating_sub(system_prompt_tokens);
        let tools_tokens = raw_tools.min(rem_after_sys);
        let rem_after_tools = rem_after_sys.saturating_sub(tools_tokens);
        let compaction_summary_tokens = raw_summary.min(rem_after_tools);
        let messages_tokens = rem_after_tools.saturating_sub(compaction_summary_tokens);

        let utilization_percent = u8::try_from(
            total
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
            total_estimated_tokens: total,
            estimate_source: projected.estimate_source,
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
