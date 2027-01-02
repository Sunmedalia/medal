//! Prompt-Cache 友好的上下文视图投影与 Token 预算控制（`Functional Core`）。
//!
//! # 设计要点
//! 将“不可变事件事实层（[`SessionState`]）”与“发送给模型的请求视图（[`ModelRequest`]）”彻底解耦：
//! - 投影总是定位当前活跃分支上最新的一条 [`medal_protocol::EntryPayload::CompactionCheckpoint`]；
//! - 把检查点摘要作为确定性的首条合成消息，然后仅拼接 `covers_up_to` 之后的增量消息；
//! - 搭配固定的 `system_prompt` 与字典序稳定的 `tools`，保证多轮请求的前缀字节完全一致，
//!   从而最大化命中 Anthropic / OpenAI 的 Prompt Cache。

mod micro_compact;
mod projection;
mod tokens;

#[cfg(test)]
mod tests;

use medal_protocol::EntryId;

use crate::error::{CoreError, StateError};
use crate::ports::{CacheTtl, ModelRequest, ThinkingConfig};
use crate::state::SessionState;
use crate::tool::ToolRegistry;

#[cfg(test)]
use micro_compact::MICRO_COMPACT_MIN_SAVED_BYTES;
pub(crate) use micro_compact::{
    find_active_prune_watermark, plan_emergency_tail_prune, plan_micro_compaction,
};
use projection::{
    ActiveWindow, estimate_effective_system_prompt_heuristic, inject_trailing_user_reminder,
    inspect_messages_heuristic, project_messages, resolve_usage_anchor_min_idx,
};
pub(crate) use projection::{
    format_todos_summary, project_messages_slice, resolve_effective_system_prompt,
};
pub use tokens::{ContextBudget, HeuristicTokenEstimator, TokenEstimateSource, TokenEstimator};
use tokens::{calibrate_with_anchor, estimate_prefix_breakdown, estimate_request_with_anchor};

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
    /// 1. 在活跃分支上倒序查找最新的一条 [`medal_protocol::EntryPayload::CompactionCheckpoint`]；
    /// 2. 若找到，则将摘要作为首条确定性合成消息，并跳过 `covers_up_to` 及之前的全部旧条目；
    /// 3. 若活跃后缀中存在粘性 [`medal_protocol::EntryPayload::ToolResultsPruned`] 水位，将截至其 `covers_up_to`
    ///    的大型旧工具输出（`> 2 KiB`）稳定折叠为保留工具名/目标参数/落盘路径的精炼占位符；
    /// 4. 若活跃后缀中存在有效厂商 `TokenUsage` 锚点，按真实输入用量叠加增量校准总估算 Token。
    pub fn project(
        state: &SessionState,
        tools: &ToolRegistry,
        budget: &ContextBudget,
        estimator: &dyn TokenEstimator,
        config: &ProjectionConfig,
    ) -> Result<ProjectedContext, CoreError> {
        if state.is_empty() {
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

        let window = ActiveWindow::new(state)?;
        let checkpoint_id = window.checkpoint.map(|(id, _)| id);
        let summary = window
            .checkpoint
            .map(|(_, summary)| (summary, state.todos_before(window.start)));
        let (prune_end, pruned_up_to) = find_active_prune_watermark(&window.entries, 0);
        let min_anchor = resolve_usage_anchor_min_idx(state, config)
            .and_then(|idx| idx.checked_sub(window.start));
        let (mut messages, mut usage_anchor) =
            project_messages(&window.entries, summary, prune_end, min_anchor);

        if state
            .thinking()
            .is_some_and(|saved| *saved != config.thinking)
        {
            usage_anchor = None;
        }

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

        let cached_tools_tokens = estimator
            .is_builtin_heuristic()
            .then(|| tools.heuristic_specs_tokens());
        let (estimated_tokens, estimate_source) =
            estimate_request_with_anchor(&request, cached_tools_tokens, usage_anchor, estimator);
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
        let (
            total,
            estimate_source,
            needs_compaction,
            checkpoint_id,
            active_message_count,
            raw_sys,
            raw_tools,
            raw_summary,
        ) = if estimator.is_builtin_heuristic() {
            Self::inspect_heuristic(state, tools, budget, config)?
        } else {
            let projected = Self::project(state, tools, budget, estimator, config)?;
            let (raw_sys, raw_tools, raw_summary) = estimate_prefix_breakdown(
                &projected.request,
                projected.checkpoint_id.is_some(),
                estimator,
            );
            (
                projected.estimated_tokens,
                projected.estimate_source,
                projected.needs_compaction,
                projected.checkpoint_id,
                projected.message_count,
                raw_sys,
                raw_tools,
                raw_summary,
            )
        };
        let active_entry_count = state.active_len();

        // 在锚点校准下总估算可能略低于原始启发式前缀之和，按序钳位确保恒等式恒成立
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
            estimate_source,
            context_window: budget.context_window,
            effective_input_limit: budget.effective_input_limit(),
            compaction_trigger_tokens: budget.compaction_trigger_tokens(),
            utilization_percent,
            needs_compaction,
            checkpoint_id,
            active_message_count,
            active_entry_count,
            total_dag_entries: state.len(),
        })
    }

    #[allow(clippy::type_complexity)]
    fn inspect_heuristic(
        state: &SessionState,
        tools: &ToolRegistry,
        budget: &ContextBudget,
        config: &ProjectionConfig,
    ) -> Result<
        (
            u64,
            TokenEstimateSource,
            bool,
            Option<EntryId>,
            usize,
            u64,
            u64,
            u64,
        ),
        CoreError,
    > {
        if state.is_empty() {
            return Err(CoreError::State(StateError::EmptySession));
        }
        if config.model_override.is_none() && state.model().is_none() {
            return Err(CoreError::Config {
                message: "session has no configured model".to_owned(),
            });
        }
        let window = ActiveWindow::new(state)?;
        let checkpoint_id = window.checkpoint.map(|(id, _)| id);
        let summary = window
            .checkpoint
            .map(|(_, summary)| (summary, state.todos_before(window.start)));
        let (prune_end, _) = find_active_prune_watermark(&window.entries, 0);
        let min_anchor = resolve_usage_anchor_min_idx(state, config)
            .and_then(|idx| idx.checked_sub(window.start));
        let thinking_mismatch = state
            .thinking()
            .is_some_and(|saved| *saved != config.thinking);

        let raw_sys = estimate_effective_system_prompt_heuristic(state, config);
        let raw_tools = tools.heuristic_specs_tokens();
        let metrics = inspect_messages_heuristic(
            &window.entries,
            summary,
            prune_end,
            min_anchor,
            thinking_mismatch,
            config.trailing_user_reminder.as_deref(),
        );
        let raw_summary = if checkpoint_id.is_some() && !metrics.message_tokens.is_empty() {
            metrics.message_tokens[0]
        } else {
            0
        };
        let base_prefix = raw_sys.saturating_add(raw_tools);
        let (estimated_tokens, estimate_source) = if let Some((anchor_msg_idx, actual_anchor_input)) =
            metrics.usage_anchor
            && anchor_msg_idx <= metrics.message_tokens.len()
        {
            let prefix_msgs = metrics.message_tokens[..anchor_msg_idx]
                .iter()
                .copied()
                .fold(0u64, u64::saturating_add);
            let delta_after_anchor = metrics.message_tokens[anchor_msg_idx..]
                .iter()
                .copied()
                .fold(0u64, u64::saturating_add);
            calibrate_with_anchor(
                base_prefix.saturating_add(prefix_msgs),
                delta_after_anchor,
                actual_anchor_input,
            )
        } else {
            let all_msgs = metrics
                .message_tokens
                .iter()
                .copied()
                .fold(0u64, u64::saturating_add);
            (
                base_prefix.saturating_add(all_msgs),
                TokenEstimateSource::Heuristic,
            )
        };
        Ok((
            estimated_tokens,
            estimate_source,
            budget.should_compact(estimated_tokens),
            checkpoint_id,
            metrics.message_tokens.len(),
            raw_sys,
            raw_tools,
            raw_summary,
        ))
    }
}

#[cfg(test)]
mod perf_bench {
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    use async_trait::async_trait;
    use medal_protocol::{
        CapabilityKind, ConcurrencySafety, ContentBlock, EntryPayload, SessionEntry, SessionId,
        StopReason, TokenUsage, ToolCallId, ToolOutputBlock, ToolSpec, TurnId,
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::error::ToolError;
    use crate::ports::{Tool, ToolContext, ToolOutput};

    struct SchemaTool(ToolSpec);

    #[async_trait]
    impl Tool for SchemaTool {
        fn spec(&self) -> ToolSpec {
            self.0.clone()
        }

        async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    fn realistic_registry() -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        for i in 0..14 {
            let schema = json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "required": ["path", "mode"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative path to inspect or modify." },
                    "mode": { "type": "string", "enum": ["read", "write", "patch", "scan"] },
                    "offset": { "type": "integer", "minimum": 1, "description": "1-based start line." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 4000 },
                    "pattern": { "type": "string", "description": "Regex or glob search filter." },
                    "include": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } },
                    "context_lines": { "type": "integer", "default": 2 },
                    "case_sensitive": { "type": "boolean", "default": true },
                    "allow_network": { "type": "boolean", "default": false },
                    "timeout_ms": { "type": "integer", "default": 120_000 },
                    "edits": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": { "type": "string" },
                                "new_text": { "type": "string" },
                                "replace_all": { "type": "boolean" }
                            }
                        }
                    }
                }
            });
            reg.register(Arc::new(SchemaTool(ToolSpec {
                name: format!("coding_tool_{i:02}"),
                description: format!(
                    "Built-in workspace tool #{i} — inspect, edit, or verify code safely."
                ),
                input_schema: schema,
                concurrency: ConcurrencySafety::ReadOnlyParallel,
                capability: CapabilityKind::FsRead,
            })))
            .unwrap();
        }
        reg
    }

    fn realistic_session(turns: usize) -> SessionState {
        let mut state = SessionState::new(SessionId::new());
        let sys_prompt = "You are medal — a meticulous Rust engineering agent.\n".repeat(40);
        state
            .apply(SessionEntry::new(
                None,
                0,
                EntryPayload::SessionCreated {
                    model: "claude-sonnet-5-6".to_owned(),
                    provider: Some("anthropic".to_owned()),
                    system_prompt: sys_prompt,
                    workspace_root: Some("/tmp/repo".to_owned()),
                    thinking: None,
                    policy_mode: None,
                },
            ))
            .unwrap();
        for t in 0..turns {
            let turn_id = TurnId::new();
            let call_id = ToolCallId::new(format!("call_{t}")).unwrap();
            state
                .apply(SessionEntry::new(
                    state.head(),
                    i64::try_from(t * 3 + 1).unwrap(),
                    EntryPayload::UserMessage {
                        content: vec![ContentBlock::text(format!(
                            "请检查并优化第 {t} 个模块的上下文投影与性能瓶颈 — 保持 API 兼容。"
                        ))],
                    },
                ))
                .unwrap();
            let usage = if t + 2 == turns {
                TokenUsage {
                    input_tokens: 45_000,
                    output_tokens: 400,
                    cache_read_tokens: 40_000,
                    cache_write_tokens: 0,
                }
            } else {
                TokenUsage::default()
            };
            state
                .apply(SessionEntry::new(
                    state.head(),
                    i64::try_from(t * 3 + 2).unwrap(),
                    EntryPayload::AssistantMessage {
                        turn_id,
                        content: vec![
                            ContentBlock::text(format!(
                                "Inspecting module {t} — checking hot path allocations."
                            )),
                            ContentBlock::ToolUse {
                                id: call_id.clone(),
                                name: "coding_tool_01".to_owned(),
                                input: json!({"path": format!("crates/core/src/mod_{t}.rs"), "mode": "read"}),
                            },
                        ],
                        usage,
                        stop_reason: StopReason::ToolUse,
                    },
                ))
                .unwrap();
            let payload =
                format!("// 模块 {t} 源码摘录 — function body\nfn work_{t}() {{ let x = 42; }}\n")
                    .repeat(24);
            state
                .apply(SessionEntry::new(
                    state.head(),
                    i64::try_from(t * 3 + 3).unwrap(),
                    EntryPayload::ToolResults {
                        turn_id,
                        results: vec![ContentBlock::ToolResult {
                            tool_use_id: call_id,
                            content: vec![ToolOutputBlock::text(payload)],
                            is_error: false,
                        }],
                        delegated_usage: TokenUsage::default(),
                    },
                ))
                .unwrap();
        }
        state
    }

    fn median_ns(mut samples: Vec<u128>) -> u128 {
        samples.sort_unstable();
        samples[samples.len() / 2]
    }

    #[test]
    #[ignore = "micro-benchmark for perf comparison"]
    fn bench_context_inspect_project_and_tokens() {
        let tools = realistic_registry();
        let state = realistic_session(160); // 481 active entries
        let budget = ContextBudget::default();
        let config = ProjectionConfig::default();

        // Warmup
        for _ in 0..5 {
            black_box(
                ContextProjector::inspect(
                    &state,
                    &tools,
                    &budget,
                    &HeuristicTokenEstimator,
                    &config,
                )
                .unwrap(),
            );
            black_box(
                ContextProjector::project(
                    &state,
                    &tools,
                    &budget,
                    &HeuristicTokenEstimator,
                    &config,
                )
                .unwrap(),
            );
        }

        let mut inspect_samples = Vec::with_capacity(51);
        for _ in 0..51 {
            let start = Instant::now();
            let res = ContextProjector::inspect(
                black_box(&state),
                black_box(&tools),
                &budget,
                &HeuristicTokenEstimator,
                &config,
            )
            .unwrap();
            inspect_samples.push(start.elapsed().as_nanos());
            black_box(res);
        }

        let mut project_samples = Vec::with_capacity(51);
        for _ in 0..51 {
            let start = Instant::now();
            let res = ContextProjector::project(
                black_box(&state),
                black_box(&tools),
                &budget,
                &HeuristicTokenEstimator,
                &config,
            )
            .unwrap();
            project_samples.push(start.elapsed().as_nanos());
            black_box(res);
        }

        let ascii_64k = "fn example_hot_path(input: &str) -> usize { input.len() }\n".repeat(1150);
        let cjk_64k = "上下文投影与性能审计 — mixed ASCII and 中文 UTF-8 payload 🚀\n".repeat(850);

        let mut ascii_samples = Vec::with_capacity(51);
        for _ in 0..51 {
            let start = Instant::now();
            let mut sum = 0u64;
            for _ in 0..200 {
                sum =
                    sum.wrapping_add(HeuristicTokenEstimator.estimate_text(black_box(&ascii_64k)));
            }
            ascii_samples.push(start.elapsed().as_nanos());
            black_box(sum);
        }

        let mut cjk_samples = Vec::with_capacity(51);
        for _ in 0..51 {
            let start = Instant::now();
            let mut sum = 0u64;
            for _ in 0..200 {
                sum = sum.wrapping_add(HeuristicTokenEstimator.estimate_text(black_box(&cjk_64k)));
            }
            cjk_samples.push(start.elapsed().as_nanos());
            black_box(sum);
        }

        println!(
            "BENCH context_inspect_p50_ns={} context_project_p50_ns={} estimate_ascii_64k_x200_p50_ns={} estimate_cjk_64k_x200_p50_ns={}",
            median_ns(inspect_samples),
            median_ns(project_samples),
            median_ns(ascii_samples),
            median_ns(cjk_samples),
        );
    }

    fn reference_estimate_text(text: &str) -> u64 {
        let mut ascii_chars: u64 = 0;
        let mut non_ascii_chars: u64 = 0;
        for ch in text.chars() {
            if ch.is_ascii() {
                ascii_chars = ascii_chars.saturating_add(1);
            } else {
                non_ascii_chars = non_ascii_chars.saturating_add(1);
            }
        }
        let ascii_tokens = ascii_chars.saturating_add(3) / 4;
        let non_ascii_tokens = non_ascii_chars.saturating_mul(2).saturating_add(2) / 3;
        ascii_tokens.saturating_add(non_ascii_tokens)
    }

    #[test]
    fn heuristic_estimate_text_matches_char_reference_across_utf8_and_chunk_boundaries() {
        let mut samples = vec![
            String::new(),
            "a".to_owned(),
            "abcd".to_owned(),
            "abcde".to_owned(),
            "café résumé naïve ß".to_owned(),
            "中文测试上下文投影 — 省略号…与全角标点！".to_owned(),
            "emoji 🚀 👨‍👩‍👧‍👦 🦀 mixed with ASCII 12345".to_owned(),
            "é".repeat(300),
            "汉".repeat(300),
            "🚀".repeat(200),
        ];
        // Explicitly exercise 255-byte chunk boundaries (254, 255, 256, 510, 511, 512)
        // with multi-byte UTF-8 sequences straddling every chunk boundary.
        for prefix_len in [252usize, 253, 254, 255, 256, 509, 510, 511, 512] {
            for suffix in ["é", "中", "🚀", "aé中🚀b", ""] {
                let mut s = "x".repeat(prefix_len);
                s.push_str(suffix);
                s.push_str(&"y".repeat(260));
                samples.push(s);
            }
        }
        for sample in &samples {
            assert_eq!(
                HeuristicTokenEstimator.estimate_text(sample),
                reference_estimate_text(sample),
                "mismatch for len={} sample={sample:?}",
                sample.len()
            );
        }
    }

    /// Wraps `HeuristicTokenEstimator` with default `is_builtin_heuristic() == false` so
    /// `ContextProjector::inspect` runs the `project() + estimate_prefix_breakdown()` reference path.
    struct ReferenceHeuristicWrapper;

    impl TokenEstimator for ReferenceHeuristicWrapper {
        fn cacheable(&self) -> bool {
            true
        }

        fn estimate_request(&self, request: &ModelRequest) -> u64 {
            HeuristicTokenEstimator.estimate_request(request)
        }

        fn estimate_parts(
            &self,
            system_prompt: &str,
            tools: &[ToolSpec],
            messages: &[medal_protocol::Message],
            max_tokens: u32,
        ) -> u64 {
            HeuristicTokenEstimator.estimate_parts(system_prompt, tools, messages, max_tokens)
        }

        fn estimate_text(&self, text: &str) -> u64 {
            HeuristicTokenEstimator.estimate_text(text)
        }
    }

    fn assert_inspect_matches_reference(
        state: &SessionState,
        tools: &ToolRegistry,
        budget: &ContextBudget,
        config: &ProjectionConfig,
        label: &str,
    ) {
        let fast =
            ContextProjector::inspect(state, tools, budget, &HeuristicTokenEstimator, config);
        let reference =
            ContextProjector::inspect(state, tools, budget, &ReferenceHeuristicWrapper, config);
        match (fast, reference) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "breakdown mismatch in case: {label}"),
            (Err(a), Err(b)) => {
                assert_eq!(
                    a.to_string(),
                    b.to_string(),
                    "error mismatch in case: {label}"
                );
            }
            (a, b) => panic!("result kind mismatch in case {label}: fast={a:?} ref={b:?}"),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn inspect_zero_clone_heuristic_matches_project_reference_across_edge_cases() {
        use medal_protocol::{TodoItem, TodoStatus};

        let mut tools = realistic_registry();
        // Also verify cached heuristic_specs_tokens matches upsert & scoped registries.
        let manual_sum: u64 = tools
            .specs()
            .iter()
            .map(HeuristicTokenEstimator::estimate_tool_spec_tokens)
            .sum();
        assert_eq!(tools.heuristic_specs_tokens(), manual_sum);
        tools.upsert(Arc::new(SchemaTool(ToolSpec {
            name: "coding_tool_00".to_owned(),
            description: "Updated description with 中文".to_owned(),
            input_schema: json!({"type": "object", "properties": {"k": {"type": "string"}}}),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        })));
        let manual_after_upsert: u64 = tools
            .specs()
            .iter()
            .map(HeuristicTokenEstimator::estimate_tool_spec_tokens)
            .sum();
        assert_eq!(tools.heuristic_specs_tokens(), manual_after_upsert);

        let budget = ContextBudget::default();

        // 1. Empty session error parity
        let empty_state = SessionState::new(SessionId::new());
        assert_inspect_matches_reference(
            &empty_state,
            &tools,
            &budget,
            &ProjectionConfig::default(),
            "empty_session",
        );

        // 2. Session with no configured model error parity
        let mut no_model = SessionState::new(SessionId::new());
        no_model
            .apply(SessionEntry::new(
                None,
                1,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text("hi")],
                },
            ))
            .unwrap();
        assert_inspect_matches_reference(
            &no_model,
            &tools,
            &budget,
            &ProjectionConfig::default(),
            "no_model",
        );

        // 3. Rich session: pre-checkpoint todos + compaction + pruned >2KiB tool outputs +
        //    out-of-order / duplicate / missing tool results + consecutive assistant with Thinking +
        //    usage anchors (valid and too-small).
        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            1,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "Base system prompt — 中文测试".to_owned(),
                workspace_root: Some("/tmp/ws".to_owned()),
                thinking: Some(ThinkingConfig::disabled()),
                policy_mode: None,
            },
        );
        let root_id = root.id;
        state.apply(root).unwrap();

        let todo_entry = SessionEntry::new(
            Some(root_id),
            2,
            EntryPayload::TodoListUpdated {
                items: vec![
                    TodoItem {
                        id: "t1".to_owned(),
                        content: "Verify zero-clone inspect".to_owned(),
                        status: TodoStatus::InProgress,
                    },
                    TodoItem {
                        id: "t2".to_owned(),
                        content: "Run benchmarks".to_owned(),
                        status: TodoStatus::Pending,
                    },
                ],
            },
        );
        let todo_id = todo_entry.id;
        state.apply(todo_entry).unwrap();

        let old_user = SessionEntry::new(
            Some(todo_id),
            3,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("old turn")],
            },
        );
        let old_user_id = old_user.id;
        state.apply(old_user).unwrap();

        let cp = SessionEntry::new(
            Some(old_user_id),
            4,
            EntryPayload::CompactionCheckpoint {
                summary: "Prior work summarized in detail — 历史总结".to_owned(),
                covers_up_to: old_user_id,
                original_entry_count: 3,
                estimated_tokens: 120,
                usage: TokenUsage::default(),
            },
        );
        let cp_id = cp.id;
        state.apply(cp).unwrap();
        assert_eq!(
            state.latest_compaction().unwrap().map(|e| e.id),
            Some(cp_id)
        );

        // 3a. Single-message tail (compaction summary only) + trailing reminder
        let reminder_cfg = ProjectionConfig {
            trailing_user_reminder: Some("Stay in plan mode.".to_owned()),
            system_prompt_suffix: Some("Extra suffix — 附加说明".to_owned()),
            ..ProjectionConfig::default()
        };
        assert_inspect_matches_reference(
            &state,
            &tools,
            &budget,
            &reminder_cfg,
            "single_checkpoint_with_reminder_and_suffix",
        );

        // Add Assistant with 3 ToolUses: 1st will be pruned (>2KiB with spill), 2nd out-of-order + dup, 3rd missing
        let t1 = TurnId::new();
        let c1 = ToolCallId::new("c1").unwrap();
        let c2 = ToolCallId::new("c2").unwrap();
        let c3 = ToolCallId::new("c3").unwrap();
        let a1 = SessionEntry::new(
            state.head(),
            5,
            EntryPayload::AssistantMessage {
                turn_id: t1,
                content: vec![
                    ContentBlock::Thinking {
                        text: "thinking step 1".to_owned(),
                        signature: Some("sig_abcdef0123456789".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::ToolUse {
                        id: c1.clone(),
                        name: "coding_tool_01".to_owned(),
                        input: json!({"path": "crates/medal-core/src/lib.rs"}),
                    },
                    ContentBlock::ToolUse {
                        id: c2.clone(),
                        name: "coding_tool_02".to_owned(),
                        input: json!({"command": "cargo test"}),
                    },
                    ContentBlock::ToolUse {
                        id: c3.clone(),
                        name: "coding_tool_03".to_owned(),
                        input: json!({"pattern": "fn main"}),
                    },
                ],
                usage: TokenUsage {
                    input_tokens: 100, // deliberately tiny (< prefix/2) to exercise fallback
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::ToolUse,
            },
        );
        state.apply(a1).unwrap();

        let big_payload = "line of tool output for micro-compact pruning\n".repeat(80);
        let tr1 = SessionEntry::new(
            state.head(),
            6,
            EntryPayload::ToolResults {
                turn_id: t1,
                results: vec![
                    // Out of order: c2 first, duplicated c2, then c1 (>2KiB + TruncatedNotice), c3 missing
                    ContentBlock::tool_result_text(c2.clone(), "short c2 ok", false),
                    ContentBlock::tool_result_text(c2, "duplicate c2 ignored", true),
                    ContentBlock::ToolResult {
                        tool_use_id: c1,
                        content: vec![
                            ToolOutputBlock::text(big_payload),
                            ToolOutputBlock::TruncatedNotice {
                                original_bytes: 9999,
                                kept_bytes: 3600,
                                spill_path: Some("/tmp/spill.log".to_owned()),
                            },
                        ],
                        is_error: true,
                    },
                ],
                delegated_usage: TokenUsage::default(),
            },
        );
        let tr1_id = tr1.id;
        state.apply(tr1).unwrap();

        // Record prune watermark covering tr1
        state
            .apply(SessionEntry::new(
                state.head(),
                7,
                EntryPayload::ToolResultsPruned {
                    covers_up_to: tr1_id,
                    pruned_count: 1,
                    saved_bytes: 3500,
                },
            ))
            .unwrap();

        // Tail is Role::Tool -> test trailing_user_reminder pushing a new User message
        assert_inspect_matches_reference(
            &state,
            &tools,
            &budget,
            &reminder_cfg,
            "tool_tail_with_prune_and_reminder",
        );

        // Consecutive Assistant messages where 2nd has Thinking (triggers synthetic "Continue.")
        let a2 = SessionEntry::new(
            state.head(),
            8,
            EntryPayload::AssistantMessage {
                turn_id: t1,
                content: vec![ContentBlock::text("partial response")],
                usage: TokenUsage::default(),
                stop_reason: StopReason::MaxTokens,
            },
        );
        state.apply(a2).unwrap();

        let a3 = SessionEntry::new(
            state.head(),
            9,
            EntryPayload::AssistantMessage {
                turn_id: t1,
                content: vec![
                    ContentBlock::Thinking {
                        text: "continued reasoning".to_owned(),
                        signature: None,
                        redacted: false,
                    },
                    ContentBlock::text("finished response"),
                ],
                usage: TokenUsage {
                    input_tokens: 18_000,
                    output_tokens: 200,
                    cache_read_tokens: 5_000,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );
        state.apply(a3).unwrap();

        // Tail is Role::Assistant with valid anchor
        assert_inspect_matches_reference(
            &state,
            &tools,
            &budget,
            &ProjectionConfig::default(),
            "assistant_tail_with_valid_anchor",
        );
        // Same state with thinking mismatch (invalidates anchor)
        let thinking_mismatch_cfg = ProjectionConfig {
            thinking: ThinkingConfig::adaptive(crate::ReasoningEffort::High),
            trailing_user_reminder: Some("ignored on assistant tail".to_owned()),
            ..ProjectionConfig::default()
        };
        assert_inspect_matches_reference(
            &state,
            &tools,
            &budget,
            &thinking_mismatch_cfg,
            "assistant_tail_thinking_mismatch",
        );

        // Add trailing UserMessage (tests Role::User tail with anchor + delta + reminder)
        state
            .apply(SessionEntry::new(
                state.head(),
                10,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text("follow-up question — 下一步")],
                },
            ))
            .unwrap();
        assert_inspect_matches_reference(
            &state,
            &tools,
            &budget,
            &reminder_cfg,
            "user_tail_with_anchor_and_reminder",
        );

        // Also test fork_to reverting past compaction checkpoint clears latest_compaction
        let mut forked = state.clone();
        forked.fork_to(old_user_id).unwrap();
        assert_eq!(forked.latest_compaction().unwrap(), None);
        assert_inspect_matches_reference(
            &forked,
            &tools,
            &budget,
            &ProjectionConfig::default(),
            "forked_before_compaction",
        );

        // Malformed log with duplicate ToolCallId in one assistant turn preserves reference parity
        let dup_id = ToolCallId::new("dup_call").unwrap();
        let mut dup_state = SessionState::new(SessionId::new());
        let dup_root = SessionEntry::new(
            None,
            1,
            EntryPayload::SessionCreated {
                model: "m".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        dup_state.apply(dup_root).unwrap();
        let dup_turn = medal_protocol::TurnId::new();
        let dup_assist = SessionEntry::new(
            dup_state.head(),
            2,
            EntryPayload::AssistantMessage {
                content: vec![
                    ContentBlock::ToolUse {
                        id: dup_id.clone(),
                        name: "read".to_owned(),
                        input: serde_json::json!({"path": "a"}),
                    },
                    ContentBlock::ToolUse {
                        id: dup_id.clone(),
                        name: "read".to_owned(),
                        input: serde_json::json!({"path": "b"}),
                    },
                ],
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
                turn_id: dup_turn,
            },
        );
        dup_state.apply(dup_assist).unwrap();
        let dup_results = SessionEntry::new(
            dup_state.head(),
            3,
            EntryPayload::ToolResults {
                results: vec![
                    ContentBlock::tool_result_text(dup_id.clone(), "first", false),
                    ContentBlock::tool_result_text(dup_id, "second", false),
                ],
                delegated_usage: TokenUsage::default(),
                turn_id: dup_turn,
            },
        );
        dup_state.apply(dup_results).unwrap();
        assert_inspect_matches_reference(
            &dup_state,
            &tools,
            &budget,
            &ProjectionConfig::default(),
            "duplicate_tool_call_id_parity",
        );
    }
}
