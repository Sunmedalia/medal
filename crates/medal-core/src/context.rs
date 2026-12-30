//! Prompt-Cache 友好的上下文视图投影与 Token 预算控制（`Functional Core`）。
//!
//! # 设计要点
//! 将“不可变事件事实层（[`SessionState`]）”与“发送给模型的请求视图（[`ModelRequest`]）”彻底解耦：
//! - 投影总是定位当前活跃分支上最新的一条 [`EntryPayload::CompactionCheckpoint`]；
//! - 把检查点摘要作为确定性的首条合成消息，然后仅拼接 `covers_up_to` 之后的增量消息；
//! - 搭配固定的 `system_prompt` 与字典序稳定的 `tools`，保证多轮请求的前缀字节完全一致，
//!   从而最大化命中 Anthropic / OpenAI 的 Prompt Cache。

use std::collections::HashMap;
use std::fmt::Write as _;

use medal_protocol::{
    ContentBlock, EntryId, EntryPayload, Message, Role, SessionEntry, TodoItem, TodoStatus,
    ToolCallId, ToolOutputBlock, ToolSpec,
};

use crate::error::{CoreError, StateError};
use crate::ports::{CacheTtl, ModelRequest, ThinkingConfig};
use crate::state::SessionState;
use crate::tool::ToolRegistry;

/// 粘性微压缩折叠单个工具输出的最小字节门槛（低于此值的小结果保持原样，避免丢失精炼 Diff 或短输出）。
pub(crate) const MICRO_COMPACT_MIN_BYTES: usize = 2_048;
/// 触发粘性微压缩至少需释放的原始字节数，避免微不足道的折叠不必要地变动缓存前缀。
pub(crate) const MICRO_COMPACT_MIN_SAVED_BYTES: usize = 4_096;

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
    /// 只有对相同请求始终给出相同结果的估算器才允许复用状态栏统计。
    fn cacheable(&self) -> bool {
        false
    }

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
    fn cacheable(&self) -> bool {
        true
    }

    fn estimate_text(&self, text: &str) -> u64 {
        if text.is_ascii() {
            return (text.len() as u64).div_ceil(4);
        }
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
            ContentBlock::Image { source, detail, .. } => {
                estimate_image_tokens(source.approx_byte_len(), detail.as_deref())
            }
            ContentBlock::Document {
                source,
                title,
                extracted_text,
                ..
            } => {
                let title_tokens = title.as_deref().map_or(0, |t| self.estimate_text(t));
                let body_tokens = if let Some(text) = extracted_text {
                    self.estimate_text(text)
                } else {
                    ((source.approx_byte_len() as u64) / 6).clamp(256, 32_768)
                };
                body_tokens.saturating_add(title_tokens).saturating_add(16)
            }
            ContentBlock::Thinking {
                text, signature, ..
            } => {
                // 加密思考签名（Anthropic signature / OpenAI encrypted_content）同样占用上下文 Token
                let sig_tokens = signature
                    .as_deref()
                    .map_or(0, |s| (s.len() as u64).saturating_add(3) / 4);
                self.estimate_text(text)
                    .saturating_add(sig_tokens)
                    .saturating_add(8)
            }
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
                        ToolOutputBlock::Image {
                            source, alt_text, ..
                        } => {
                            let alt = alt_text.as_deref().map_or(0, |t| self.estimate_text(t));
                            sum = sum
                                .saturating_add(estimate_image_tokens(
                                    source.approx_byte_len(),
                                    None,
                                ))
                                .saturating_add(alt);
                        }
                        ToolOutputBlock::Resource {
                            uri,
                            title,
                            text,
                            source,
                            ..
                        } => {
                            let meta_tokens = self.estimate_text(uri).saturating_add(
                                title.as_deref().map_or(0, |t| self.estimate_text(t)),
                            );
                            let payload_tokens = if let Some(t) = text {
                                self.estimate_text(t)
                            } else if let Some(src) = source {
                                ((src.approx_byte_len() as u64) / 6).clamp(256, 32_768)
                            } else {
                                16
                            };
                            sum = sum
                                .saturating_add(meta_tokens)
                                .saturating_add(payload_tokens);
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

/// 按多模态视觉模型常见计费粒度估算单张图片的上下文 Token 占用。
fn estimate_image_tokens(approx_bytes: usize, detail: Option<&str>) -> u64 {
    if let Some(d) = detail
        && d.eq_ignore_ascii_case("low")
    {
        return 256;
    }
    let scaled = (approx_bytes as u64) / 256;
    scaled.clamp(1_024, 4_096)
}

/// 标记本次上下文 Token 估算的数据来源。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TokenEstimateSource {
    /// 纯启发式估算（尚无有效厂商用量锚点，或锚点后发生过模型切换/裁剪等结构变化）。
    #[default]
    Heuristic,
    /// 以活跃分支最近一次厂商上报的 `AssistantMessage.usage.total_input_tokens()` 为锚点叠加增量估算。
    AnchoredUsage,
}

impl TokenEstimateSource {
    /// 返回面向诊断视图的人类可读标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Heuristic => "heuristic",
            Self::AnchoredUsage => "provider-calibrated",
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
                    record_tool_call_hints(content, &mut tool_call_hints);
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

/// 纯函数：计算是否值得写入一条新的粘性微压缩水位节点（折叠陈旧大型工具输出，保留最近 `keep_recent_batches` 批原文）。
pub(crate) fn plan_micro_compaction(
    state: &SessionState,
    keep_recent_batches: usize,
) -> Result<Option<MicroCompactionPlan>, CoreError> {
    plan_micro_compaction_with_threshold(state, keep_recent_batches, MICRO_COMPACT_MIN_SAVED_BYTES)
}

/// 应急溢出恢复专用：折叠活跃分支截至最新一批（含最新 `ToolResults`）的超长工具输出，
/// 尽量避免在单批工具结果过大时直接回退为全量压缩丢失本轮上下文结构。
pub(crate) fn plan_emergency_tail_prune(
    state: &SessionState,
) -> Result<Option<MicroCompactionPlan>, CoreError> {
    plan_micro_compaction_with_threshold(state, 0, 1)
}

fn plan_micro_compaction_with_threshold(
    state: &SessionState,
    keep_recent_batches: usize,
    min_saved_bytes: usize,
) -> Result<Option<MicroCompactionPlan>, CoreError> {
    let branch = state.active_branch()?;
    if branch.is_empty() {
        return Ok(None);
    }

    let (start_idx, _, _) = find_active_checkpoint_start(&branch);
    let (prev_prune_end, _) = find_active_prune_watermark(&branch, start_idx);

    let tool_result_positions: Vec<usize> = branch
        .iter()
        .enumerate()
        .skip(start_idx)
        .filter_map(|(idx, entry)| {
            matches!(entry.payload, EntryPayload::ToolResults { .. }).then_some(idx)
        })
        .collect();

    if tool_result_positions.len() <= keep_recent_batches {
        return Ok(None);
    }

    let cutoff_idx = tool_result_positions[tool_result_positions.len() - keep_recent_batches - 1];
    if prev_prune_end.is_some_and(|prev| cutoff_idx <= prev) {
        return Ok(None);
    }

    let scan_from = prev_prune_end.map_or(start_idx, |prev| prev + 1);
    let mut tool_call_hints: HashMap<ToolCallId, String> = HashMap::new();
    for entry in branch
        .iter()
        .skip(start_idx)
        .take(cutoff_idx + 1 - start_idx)
    {
        if let EntryPayload::AssistantMessage { content, .. } = &entry.payload {
            record_tool_call_hints(content, &mut tool_call_hints);
        }
    }

    let mut pruned_count = 0usize;
    let mut saved_bytes = 0usize;
    for entry in branch
        .iter()
        .skip(scan_from)
        .take(cutoff_idx + 1 - scan_from)
    {
        if let EntryPayload::ToolResults { results, .. } = &entry.payload {
            for block in results {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = block
                {
                    let raw_bytes = tool_output_payload_bytes(content);
                    if raw_bytes > MICRO_COMPACT_MIN_BYTES {
                        let stub = build_pruned_stub(
                            tool_use_id,
                            content,
                            *is_error,
                            raw_bytes,
                            &tool_call_hints,
                        );
                        pruned_count += 1;
                        saved_bytes =
                            saved_bytes.saturating_add(raw_bytes.saturating_sub(stub.len()));
                    }
                }
            }
        }
    }

    if pruned_count == 0 || saved_bytes < min_saved_bytes {
        return Ok(None);
    }

    Ok(Some(MicroCompactionPlan {
        covers_up_to: branch[cutoff_idx].id,
        pruned_count,
        saved_bytes,
    }))
}

/// 将指定有序条目列表投影为与主请求字节一致的消息列表（供 Cache-Warm 压缩构建热缓存前缀）。
///
/// 当活跃分支的 `ToolResultsPruned` 节点位于待压缩切片之后时，调用方可通过 `external_prune_up_to`
/// 传入对应裁剪截止节点；当待压缩切片以历史 `CompactionCheckpoint` 开头且其之前的分支存在
/// `TodoListUpdated` 时，可通过 `pre_checkpoint_todos` 传入对应任务列表，确保热前缀首条消息
/// 与 [`ContextProjector::project`] 保持字节完全一致而不击穿 Prompt Cache。
pub(crate) fn project_messages_slice(
    entries: &[SessionEntry],
    external_prune_up_to: Option<EntryId>,
    pre_checkpoint_todos: &[TodoItem],
) -> Vec<Message> {
    let refs: Vec<&SessionEntry> = entries.iter().collect();
    let (start_idx, _, summary_text) = find_active_checkpoint_start(&refs);
    let (mut prune_end_idx, _) = find_active_prune_watermark(&refs, start_idx);
    if let Some(target_id) = external_prune_up_to
        && let Some(ext_pos) = refs
            .iter()
            .enumerate()
            .skip(start_idx)
            .find_map(|(idx, entry)| (entry.id == target_id).then_some(idx))
    {
        prune_end_idx = Some(prune_end_idx.map_or(ext_pos, |cur| cur.max(ext_pos)));
    }

    let mut messages = Vec::new();
    if let Some(summary) = summary_text {
        let compacted_todos = find_latest_todos_in_slice(&refs[..start_idx])
            .or_else(|| (!pre_checkpoint_todos.is_empty()).then_some(pre_checkpoint_todos));
        messages.push(build_compaction_summary_message(summary, compacted_todos));
    }

    let mut tool_call_hints: HashMap<ToolCallId, String> = HashMap::new();
    for (idx, entry) in refs.iter().enumerate().skip(start_idx) {
        match &entry.payload {
            EntryPayload::UserMessage { content } => {
                append_tool_results(&mut messages, Vec::new());
                messages.push(Message::new(Role::User, content.clone()));
            }
            EntryPayload::AssistantMessage { content, .. } => {
                append_tool_results(&mut messages, Vec::new());
                record_tool_call_hints(content, &mut tool_call_hints);
                let _ = push_assistant_message(&mut messages, content.clone());
            }
            EntryPayload::ToolResults { results, .. } => {
                let effective_results = if prune_end_idx.is_some_and(|end| idx <= end) {
                    prune_tool_result_blocks(results, &tool_call_hints)
                } else {
                    results.clone()
                };
                append_tool_results(&mut messages, effective_results);
            }
            _ => {}
        }
    }

    append_tool_results(&mut messages, Vec::new());
    messages
}

fn has_thinking_block(blocks: &[ContentBlock]) -> bool {
    blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Thinking { .. }))
}

/// 推入 `Role::Assistant` 消息并在必要时插入最小合成用户边界，
/// 防止来自 `todo_nudges` 或 `MaxTokens` 续写的连续助手消息在下游合并时把新的 `Thinking` 块排在旧正文之后。
fn push_assistant_message(messages: &mut Vec<Message>, content: Vec<ContentBlock>) -> usize {
    if let Some(prev) = messages.last()
        && prev.role == Role::Assistant
        && has_thinking_block(&content)
    {
        messages.push(Message::user_text("Continue."));
    }
    let msg_idx = messages.len();
    messages.push(Message::new(Role::Assistant, content));
    msg_idx
}

fn resolve_usage_anchor_min_idx(
    branch: &[&SessionEntry],
    config: &ProjectionConfig,
) -> Option<usize> {
    let has_prompt_override =
        config.system_prompt_override.is_some() || config.system_prompt_suffix.is_some();
    match config.usage_anchor_after {
        Some(after_id) => Some(
            branch
                .iter()
                .position(|e| e.id == after_id)
                .unwrap_or(branch.len()),
        ),
        None if has_prompt_override => Some(branch.len()),
        None => None,
    }
}

fn inject_trailing_user_reminder(messages: &mut Vec<Message>, reminder: Option<&str>) {
    let Some(reminder) = reminder.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let reminder_block =
        ContentBlock::text(format!("<system_reminder>\n{reminder}\n</system_reminder>"));
    match messages.last_mut() {
        Some(last) if last.role == Role::User => {
            // 始终作为独立 ContentBlock::Text 追加到尾部用户消息，绝不与前序文本块合并，
            // 使 Anthropic 适配器能将 cache_control 断点精确落在 <system_reminder> 之前。
            last.content.push(reminder_block);
        }
        Some(last) if last.role == Role::Tool => {
            messages.push(Message::new(Role::User, vec![reminder_block]));
        }
        // 空对话或末尾为 Assistant（如空闲 /context 检视或 PauseTurn 续跑）时绝不追加幽灵用户消息
        _ => {}
    }
}

pub(crate) fn format_todos_summary(items: &[TodoItem]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let mut out = String::new();
    for item in items {
        let status = match item.status {
            TodoStatus::Pending => "pending",
            TodoStatus::InProgress => "in_progress",
            TodoStatus::Completed => "completed",
            TodoStatus::Cancelled => "cancelled",
        };
        let _ = writeln!(out, "- [{status}] ({}) {}", item.id, item.content);
    }
    Some(out.trim_end().to_owned())
}

fn find_latest_todos_in_slice<'a>(entries: &[&'a SessionEntry]) -> Option<&'a [TodoItem]> {
    entries.iter().rev().find_map(|entry| match &entry.payload {
        EntryPayload::TodoListUpdated { items } => Some(items.as_slice()),
        _ => None,
    })
}

fn build_compaction_summary_message(summary: &str, todos: Option<&[TodoItem]>) -> Message {
    let mut body = format!("[Conversation Summary — prior context compacted]\n{summary}");
    if let Some(items) = todos
        && let Some(formatted) = format_todos_summary(items)
    {
        body.push_str("\n\n[Active Todo List]\n");
        body.push_str(&formatted);
    }
    Message::user_text(body)
}

pub(crate) fn resolve_effective_system_prompt(
    state: &SessionState,
    config: &ProjectionConfig,
) -> String {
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
    system_prompt
}

fn find_active_checkpoint_start<'a>(
    branch: &'a [&'a SessionEntry],
) -> (usize, Option<EntryId>, Option<&'a str>) {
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

    match latest_cp {
        Some((cp_idx, cp_id, summary, covers_up_to)) => {
            let after_covered = branch
                .iter()
                .position(|e| e.id == covers_up_to)
                .map_or(cp_idx + 1, |pos| pos + 1);
            (after_covered, Some(cp_id), Some(summary))
        }
        None => (0, None, None),
    }
}

pub(crate) fn find_active_prune_watermark(
    branch: &[&SessionEntry],
    start_idx: usize,
) -> (Option<usize>, Option<EntryId>) {
    let latest_prune = branch
        .iter()
        .enumerate()
        .skip(start_idx)
        .rev()
        .find_map(|(_, entry)| {
            if let EntryPayload::ToolResultsPruned { covers_up_to, .. } = &entry.payload {
                Some(*covers_up_to)
            } else {
                None
            }
        });

    let Some(target_id) = latest_prune else {
        return (None, None);
    };
    let pos = branch
        .iter()
        .enumerate()
        .skip(start_idx)
        .find_map(|(idx, entry)| (entry.id == target_id).then_some(idx));
    (pos, pos.map(|_| target_id))
}

fn record_tool_call_hints(blocks: &[ContentBlock], hints: &mut HashMap<ToolCallId, String>) {
    for block in blocks {
        if let ContentBlock::ToolUse { id, name, input } = block {
            let arg_hint = input
                .get("path")
                .or_else(|| input.get("command"))
                .or_else(|| input.get("pattern"))
                .or_else(|| input.get("base_dir"))
                .or_else(|| input.get("prompt"))
                .and_then(serde_json::Value::as_str)
                .map(|s| medal_protocol::collapse_whitespace_preview(s, 60));
            let label = match arg_hint {
                Some(arg) if !arg.is_empty() => format!("{name}({arg})"),
                _ => name.clone(),
            };
            hints.insert(id.clone(), label);
        }
    }
}

fn tool_output_payload_bytes(blocks: &[ToolOutputBlock]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            ToolOutputBlock::Text { text } => text.len(),
            ToolOutputBlock::Image { source, .. } => source.approx_byte_len(),
            ToolOutputBlock::Resource { text, source, .. } => {
                text.as_deref().map_or(0, str::len)
                    + source
                        .as_ref()
                        .map_or(0, medal_protocol::MediaSource::approx_byte_len)
            }
            _ => 0,
        })
        .sum()
}

fn build_pruned_stub(
    tool_use_id: &ToolCallId,
    content: &[ToolOutputBlock],
    is_error: bool,
    raw_bytes: usize,
    hints: &HashMap<ToolCallId, String>,
) -> String {
    let label = hints
        .get(tool_use_id)
        .map_or(tool_use_id.as_str(), String::as_str);
    let spill_path = content.iter().find_map(|b| match b {
        ToolOutputBlock::TruncatedNotice { spill_path, .. } => spill_path.as_deref(),
        _ => None,
    });
    let err_tag = if is_error { ", error" } else { "" };
    let mut stub = String::new();
    let _ = write!(
        stub,
        "[Tool result cleared to save context: {label}, {raw_bytes} bytes{err_tag}"
    );
    if let Some(path) = spill_path {
        let _ = write!(stub, "; full output saved at {path}");
    } else {
        stub.push_str("; re-run tool if details are needed");
    }
    stub.push(']');
    stub
}

fn prune_tool_result_blocks(
    results: &[ContentBlock],
    hints: &HashMap<ToolCallId, String>,
) -> Vec<ContentBlock> {
    results
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let raw_bytes = tool_output_payload_bytes(content);
                if raw_bytes > MICRO_COMPACT_MIN_BYTES {
                    let stub = build_pruned_stub(tool_use_id, content, *is_error, raw_bytes, hints);
                    ContentBlock::tool_result_text(tool_use_id.clone(), stub, *is_error)
                } else {
                    block.clone()
                }
            }
            other => other.clone(),
        })
        .collect()
}

fn estimate_request_with_anchor(
    request: &ModelRequest,
    usage_anchor: Option<(usize, u64)>,
    estimator: &dyn TokenEstimator,
) -> (u64, TokenEstimateSource) {
    let heuristic_total = estimator.estimate_request(request);
    let Some((anchor_msg_idx, actual_anchor_input)) = usage_anchor else {
        return (heuristic_total, TokenEstimateSource::Heuristic);
    };
    if anchor_msg_idx > request.messages.len() {
        return (heuristic_total, TokenEstimateSource::Heuristic);
    }

    // 仅克隆锚点之后的尾部消息（通常仅 1-2 条）来测算增量，避免深拷贝海量历史前缀、系统提示词和工具列表
    let empty_shell = |messages: Vec<Message>| ModelRequest {
        model: String::new(),
        system_prompt: String::new(),
        messages,
        tools: Vec::new(),
        max_tokens: request.max_tokens,
        temperature: None,
        thinking: ThinkingConfig::disabled(),
        enable_prompt_cache: false,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };
    let base_overhead = estimator.estimate_request(&empty_shell(Vec::new()));
    let suffix_est =
        estimator.estimate_request(&empty_shell(request.messages[anchor_msg_idx..].to_vec()));
    let delta_after_anchor = suffix_est.saturating_sub(base_overhead);
    let heuristic_prefix = heuristic_total.saturating_sub(delta_after_anchor);
    // 防御异常兼容网关或测试桩返回缺失 cached_tokens 的极小数值（低于启发式一半时安全回退启发式）
    if actual_anchor_input < heuristic_prefix / 2 {
        return (heuristic_total, TokenEstimateSource::Heuristic);
    }

    let calibrated = actual_anchor_input.saturating_add(delta_after_anchor);
    (calibrated, TokenEstimateSource::AnchoredUsage)
}

fn estimate_prefix_breakdown(
    request: &ModelRequest,
    has_checkpoint: bool,
    estimator: &dyn TokenEstimator,
) -> (u64, u64, u64) {
    // 使用轻量空消息骨架测量系统提示词与工具规格，避免深拷贝海量消息正文
    let base_shell = |tools: Vec<ToolSpec>, messages: Vec<Message>| ModelRequest {
        model: String::new(),
        system_prompt: request.system_prompt.clone(),
        messages,
        tools,
        max_tokens: request.max_tokens,
        temperature: None,
        thinking: ThinkingConfig::disabled(),
        enable_prompt_cache: false,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };

    let sys_tokens = estimator.estimate_request(&base_shell(Vec::new(), Vec::new()));
    let sys_and_tools = estimator.estimate_request(&base_shell(request.tools.clone(), Vec::new()));
    let tools_tokens = sys_and_tools.saturating_sub(sys_tokens);

    let summary_tokens = if has_checkpoint && !request.messages.is_empty() {
        let with_summary =
            estimator.estimate_request(&base_shell(Vec::new(), vec![request.messages[0].clone()]));
        with_summary.saturating_sub(sys_tokens)
    } else {
        0
    };

    (sys_tokens, tools_tokens, summary_tokens)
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
                provider: None,
                system_prompt: String::new(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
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
                provider: None,
                system_prompt: "You are medal.".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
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
                usage: TokenUsage::default(),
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
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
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
                    provider: None,
                    system_prompt: "sys".to_owned(),
                    workspace_root: None,
                    thinking: None,
                    policy_mode: None,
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
    #[allow(clippy::too_many_lines)]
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
                provider: None,
                system_prompt: String::new(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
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
                usage: TokenUsage::default(),
            },
        );
        // 检查点之后的孤立 ToolResults（前序为合成 User 摘要而非 ToolUse）应被过滤
        let orphan_tr = SessionEntry::new(
            Some(cp.id),
            40,
            EntryPayload::ToolResults {
                turn_id: TurnId::new(),
                results: vec![ContentBlock::tool_result_text(orphan_id, "stale", false)],
                delegated_usage: TokenUsage::default(),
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
                delegated_usage: TokenUsage::default(),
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
                ..ContextBudget::default()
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
                provider: None,
                system_prompt: "You are medal.".to_owned(),
                workspace_root: Some("/tmp/repo".to_owned()),
                thinking: None,
                policy_mode: None,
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
                usage: TokenUsage::default(),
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

    #[test]
    fn anchors_token_estimate_on_provider_usage_and_resets_after_model_change() {
        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("let x = vec![1, 2, 3];".repeat(20))],
            },
        );
        let a1 = SessionEntry::new(
            Some(u1.id),
            30,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("analyzed")],
                usage: TokenUsage {
                    input_tokens: 200,
                    output_tokens: 15,
                    cache_read_tokens: 800,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );
        let u2 = SessionEntry::new(
            Some(a1.id),
            40,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("next step")],
            },
        );
        for e in [root, u1, a1, u2] {
            state.apply(e).unwrap();
        }

        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        assert_eq!(
            projected.estimate_source,
            TokenEstimateSource::AnchoredUsage
        );
        assert!(projected.estimated_tokens >= 1_000);

        let breakdown = ContextProjector::inspect(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        assert_eq!(
            breakdown.estimate_source,
            TokenEstimateSource::AnchoredUsage
        );
        assert_eq!(
            breakdown.system_prompt_tokens
                + breakdown.tools_tokens
                + breakdown.compaction_summary_tokens
                + breakdown.messages_tokens,
            breakdown.total_estimated_tokens
        );

        // ModelChanged 之后应自动清空旧锚点，回退启发式
        let mc = SessionEntry::new(
            state.head(),
            50,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: None,
            },
        );
        state.apply(mc).unwrap();
        let after_switch = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        assert_eq!(after_switch.estimate_source, TokenEstimateSource::Heuristic);
    }

    #[test]
    fn sticky_micro_compaction_prunes_stale_large_results_and_keeps_recent_and_spill_paths() {
        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        state.apply(root).unwrap();
        state
            .apply(SessionEntry::new(
                state.head(),
                20,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text("investigate repo")],
                },
            ))
            .unwrap();

        let mut tr_ids = Vec::new();
        for step in 0..3_usize {
            let call_id = ToolCallId::new(format!("call_{step}")).unwrap();
            let turn_id = TurnId::new();
            state
                .apply(SessionEntry::new(
                    state.head(),
                    30 + i64::try_from(step * 2).unwrap(),
                    EntryPayload::AssistantMessage {
                        turn_id,
                        content: vec![ContentBlock::ToolUse {
                            id: call_id.clone(),
                            name: "read_file".to_owned(),
                            input: serde_json::json!({"path": format!("src/file_{step}.rs")}),
                        }],
                        usage: TokenUsage::default(),
                        stop_reason: StopReason::ToolUse,
                    },
                ))
                .unwrap();
            let tr = SessionEntry::new(
                state.head(),
                31 + i64::try_from(step * 2).unwrap(),
                EntryPayload::ToolResults {
                    turn_id,
                    results: vec![ContentBlock::ToolResult {
                        tool_use_id: call_id,
                        content: vec![
                            ToolOutputBlock::text(format!("DATA_{step}_").repeat(800)),
                            ToolOutputBlock::TruncatedNotice {
                                original_bytes: 9_000,
                                kept_bytes: 5_600,
                                spill_path: Some(format!("/tmp/spill_{step}.txt")),
                            },
                        ],
                        is_error: false,
                    }],
                    delegated_usage: TokenUsage::default(),
                },
            );
            tr_ids.push(tr.id);
            state.apply(tr).unwrap();
        }

        // 保留最近 2 批工具结果 -> 计划应覆盖第 0 批
        let plan = plan_micro_compaction(&state, 2).unwrap().unwrap();
        assert_eq!(plan.covers_up_to, tr_ids[0]);
        assert_eq!(plan.pruned_count, 1);
        assert!(plan.saved_bytes >= MICRO_COMPACT_MIN_SAVED_BYTES);

        state
            .apply(SessionEntry::new(
                state.head(),
                100,
                EntryPayload::ToolResultsPruned {
                    covers_up_to: plan.covers_up_to,
                    pruned_count: plan.pruned_count,
                    saved_bytes: plan.saved_bytes,
                },
            ))
            .unwrap();

        // 重复规划同一水位应返回 None（粘性不抖动）
        assert!(plan_micro_compaction(&state, 2).unwrap().is_none());

        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        let dump = format!("{:?}", projected.request.messages);
        assert!(dump.contains("Tool result cleared to save context: read_file(src/file_0.rs)"));
        assert!(dump.contains("/tmp/spill_0.txt"));
        assert!(!dump.contains("DATA_0_DATA_0_"));
        // 最近两批保持原样
        assert!(dump.contains("DATA_1_"));
        assert!(dump.contains("DATA_2_"));
    }

    #[test]
    fn project_messages_slice_respects_external_prune_watermark() {
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("inspect")],
            },
        );
        let c0 = ToolCallId::new("call_0").unwrap();
        let c1 = ToolCallId::new("call_1").unwrap();
        let t = TurnId::new();
        let a0 = SessionEntry::new(
            Some(u1.id),
            30,
            EntryPayload::AssistantMessage {
                turn_id: t,
                content: vec![ContentBlock::ToolUse {
                    id: c0.clone(),
                    name: "read_file".to_owned(),
                    input: serde_json::json!({"path": "src/file_0.rs"}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let tr0 = SessionEntry::new(
            Some(a0.id),
            31,
            EntryPayload::ToolResults {
                turn_id: t,
                results: vec![ContentBlock::tool_result_text(
                    c0,
                    "DATA_0_".repeat(600),
                    false,
                )],
                delegated_usage: TokenUsage::default(),
            },
        );
        let a1 = SessionEntry::new(
            Some(tr0.id),
            32,
            EntryPayload::AssistantMessage {
                turn_id: t,
                content: vec![ContentBlock::ToolUse {
                    id: c1.clone(),
                    name: "read_file".to_owned(),
                    input: serde_json::json!({"path": "src/file_1.rs"}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let tr1 = SessionEntry::new(
            Some(a1.id),
            33,
            EntryPayload::ToolResults {
                turn_id: t,
                results: vec![ContentBlock::tool_result_text(
                    c1,
                    "DATA_1_".repeat(600),
                    false,
                )],
                delegated_usage: TokenUsage::default(),
            },
        );

        let tr0_id = tr0.id;
        let warm_msgs = project_messages_slice(&[root, u1, a0, tr0, a1, tr1], Some(tr0_id), &[]);
        let warm_dump = format!("{warm_msgs:?}");
        assert!(
            warm_dump.contains("Tool result cleared to save context: read_file(src/file_0.rs)")
        );
        assert!(!warm_dump.contains("DATA_0_DATA_0_"));
        assert!(warm_dump.contains("DATA_1_"));
    }

    #[test]
    fn compaction_checkpoint_invalidates_pre_compaction_usage_anchor_on_retained_tail() {
        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("huge old turn ".repeat(2_000))],
            },
        );
        let a1 = SessionEntry::new(
            Some(u1.id),
            30,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("old reply")],
                usage: TokenUsage {
                    input_tokens: 9_000,
                    output_tokens: 50,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );
        let u2 = SessionEntry::new(
            Some(a1.id),
            40,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("recent retained step")],
            },
        );
        // 保留尾部中的 AssistantMessage 携带压缩前的高额 usage（12_000）
        let a2 = SessionEntry::new(
            Some(u2.id),
            50,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("short recent reply")],
                usage: TokenUsage {
                    input_tokens: 12_000,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );
        // 检查点覆盖 u1..a1，保留 u2..a2
        let cp = SessionEntry::new(
            Some(a2.id),
            60,
            EntryPayload::CompactionCheckpoint {
                summary: "compact summary".to_owned(),
                covers_up_to: a1.id,
                original_entry_count: 2,
                estimated_tokens: 12,
                usage: TokenUsage::default(),
            },
        );
        for e in [root, u1, a1, u2, a2, cp] {
            state.apply(e).unwrap();
        }

        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        assert_eq!(projected.estimate_source, TokenEstimateSource::Heuristic);
        assert!(
            projected.estimated_tokens < 1_000,
            "stale pre-compaction usage must not inflate post-compaction estimate, got {}",
            projected.estimated_tokens
        );
    }

    #[test]
    fn micro_compaction_prunes_oversized_multimodal_image_tool_results() {
        let call_id = ToolCallId::new("call_img").unwrap();
        let big_b64 = "A".repeat(8_192);
        let blocks = vec![ContentBlock::ToolResult {
            tool_use_id: call_id.clone(),
            content: vec![
                ToolOutputBlock::text("screenshot.png"),
                ToolOutputBlock::image_base64("image/png", big_b64, Some("screenshot.png".into())),
            ],
            is_error: false,
        }];
        let mut hints = HashMap::new();
        hints.insert(call_id, "read_file(screenshot.png)".to_owned());
        let pruned = prune_tool_result_blocks(&blocks, &hints);
        let ContentBlock::ToolResult { content, .. } = &pruned[0] else {
            panic!("expected ToolResult");
        };
        assert_eq!(content.len(), 1);
        match &content[0] {
            ToolOutputBlock::Text { text } => {
                assert!(text.contains("Tool result cleared"), "{text}");
                assert!(text.contains("read_file(screenshot.png)"), "{text}");
            }
            other => panic!("expected pruned text stub, got {other:?}"),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn projector_preserves_active_todos_across_compaction_and_invalidates_anchor_on_config_changes()
    {
        use medal_protocol::{PolicyMode, ReasoningEffort, TodoItem, TodoStatus};

        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "BASE_SYS".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("implement p0 fixes")],
            },
        );
        let todos = SessionEntry::new(
            Some(u1.id),
            25,
            EntryPayload::TodoListUpdated {
                items: vec![
                    TodoItem {
                        id: "1".to_owned(),
                        content: "Harden shell lexer".to_owned(),
                        status: TodoStatus::InProgress,
                    },
                    TodoItem {
                        id: "2".to_owned(),
                        content: "Preserve todos after compaction".to_owned(),
                        status: TodoStatus::Pending,
                    },
                ],
            },
        );
        let a1 = SessionEntry::new(
            Some(todos.id),
            30,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("started")],
                usage: TokenUsage {
                    input_tokens: 1_500,
                    output_tokens: 40,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );
        let cp = SessionEntry::new(
            Some(a1.id),
            40,
            EntryPayload::CompactionCheckpoint {
                summary: "Prior work summarized.".to_owned(),
                covers_up_to: a1.id,
                original_entry_count: 3,
                estimated_tokens: 20,
                usage: TokenUsage::default(),
            },
        );
        let u2 = SessionEntry::new(
            Some(cp.id),
            50,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("continue")],
            },
        );
        let a2 = SessionEntry::new(
            Some(u2.id),
            60,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("continuing")],
                usage: TokenUsage {
                    input_tokens: 1_200,
                    output_tokens: 30,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );
        for e in [root, u1, todos, a1, cp, u2, a2.clone()] {
            state.apply(e).unwrap();
        }

        // 1. 压缩后的首条合成摘要消息必须保留压缩前活跃 todos，且 trailing_user_reminder 不改写 system_prompt；
        //    当对话以 Assistant 收尾时（空闲 /context 检视）不追加幽灵用户消息。
        let cfg = ProjectionConfig {
            trailing_user_reminder: Some("Plan reminder".to_owned()),
            ..ProjectionConfig::default()
        };
        let proj = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &cfg,
        )
        .unwrap();
        assert_eq!(proj.request.system_prompt, "BASE_SYS");
        let summary_dump = format!("{:?}", proj.request.messages[0]);
        assert!(summary_dump.contains("[Active Todo List]"));
        assert!(summary_dump.contains("Harden shell lexer"));
        assert!(summary_dump.contains("Preserve todos after compaction"));
        assert_eq!(proj.request.messages.len(), 3);
        assert_eq!(
            proj.request.messages.last().map(|m| m.role),
            Some(Role::Assistant)
        );
        assert!(!format!("{:?}", proj.request.messages.last()).contains("<system_reminder>"));
        assert_eq!(proj.estimate_source, TokenEstimateSource::AnchoredUsage);

        // inspect 同样不得因 trailing_user_reminder 虚增 active_message_count
        let breakdown = ContextProjector::inspect(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &cfg,
        )
        .unwrap();
        assert_eq!(breakdown.active_message_count, 3);

        // 2. usage_anchor_after 边界应使旧锚点失效
        let cfg_invalidated = ProjectionConfig {
            usage_anchor_after: Some(a2.id),
            ..ProjectionConfig::default()
        };
        let proj_inv = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &cfg_invalidated,
        )
        .unwrap();
        assert_eq!(proj_inv.estimate_source, TokenEstimateSource::Heuristic);

        // 3. ThinkingChanged 与 PolicyModeChanged 应使旧锚点失效
        let mut state_thinking = state.clone();
        state_thinking
            .apply(SessionEntry::new(
                state_thinking.head(),
                70,
                EntryPayload::ThinkingChanged {
                    thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
                },
            ))
            .unwrap();
        let proj_t = ContextProjector::project(
            &state_thinking,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        assert_eq!(proj_t.estimate_source, TokenEstimateSource::Heuristic);

        let mut state_mode = state;
        state_mode
            .apply(SessionEntry::new(
                state_mode.head(),
                70,
                EntryPayload::PolicyModeChanged {
                    previous: PolicyMode::Standard,
                    current: PolicyMode::Plan,
                },
            ))
            .unwrap();
        let proj_m = ContextProjector::project(
            &state_mode,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        assert_eq!(proj_m.estimate_source, TokenEstimateSource::Heuristic);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn trailing_user_reminder_emits_distinct_text_block_and_skips_trailing_assistant() {
        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "BASE".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("plan this feature")],
            },
        );
        state.apply(root).unwrap();
        state.apply(u1).unwrap();

        let cfg = ProjectionConfig {
            trailing_user_reminder: Some("Plan mode active".to_owned()),
            ..ProjectionConfig::default()
        };

        // 末尾为 Role::User：独立追加第 2 个 ContentBlock::Text，不合并进原用户文本块
        let proj_user = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &cfg,
        )
        .unwrap();
        assert_eq!(proj_user.request.messages.len(), 1);
        let user_msg = &proj_user.request.messages[0];
        assert_eq!(user_msg.role, Role::User);
        assert_eq!(user_msg.content.len(), 2);
        assert_eq!(user_msg.content[0], ContentBlock::text("plan this feature"));
        assert_eq!(
            user_msg.content[1],
            ContentBlock::text("<system_reminder>\nPlan mode active\n</system_reminder>")
        );

        // 末尾为 Role::Tool：追加独立 Role::User 提醒消息（便于多步工具循环保持 Plan 约束）
        let call_id = ToolCallId::new("c_plan").unwrap();
        let turn_id = TurnId::new();
        state
            .apply(SessionEntry::new(
                state.head(),
                30,
                EntryPayload::AssistantMessage {
                    turn_id,
                    content: vec![ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: "read_file".to_owned(),
                        input: serde_json::json!({"path": "src/lib.rs"}),
                    }],
                    usage: TokenUsage::default(),
                    stop_reason: StopReason::ToolUse,
                },
            ))
            .unwrap();
        state
            .apply(SessionEntry::new(
                state.head(),
                40,
                EntryPayload::ToolResults {
                    turn_id,
                    results: vec![ContentBlock::tool_result_text(
                        call_id,
                        "fn main() {}",
                        false,
                    )],
                    delegated_usage: TokenUsage::default(),
                },
            ))
            .unwrap();
        let proj_tool = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &cfg,
        )
        .unwrap();
        assert_eq!(proj_tool.request.messages.len(), 4);
        assert_eq!(proj_tool.request.messages[2].role, Role::Tool);
        assert_eq!(proj_tool.request.messages[3].role, Role::User);
        assert_eq!(
            proj_tool.request.messages[3].content,
            vec![ContentBlock::text(
                "<system_reminder>\nPlan mode active\n</system_reminder>"
            )]
        );

        // 末尾为 Role::Assistant：不追加幽灵用户消息，inspect 计数保持精确
        state
            .apply(SessionEntry::new(
                state.head(),
                50,
                EntryPayload::AssistantMessage {
                    turn_id,
                    content: vec![ContentBlock::text("Here is the plan.")],
                    usage: TokenUsage::default(),
                    stop_reason: StopReason::EndTurn,
                },
            ))
            .unwrap();
        let breakdown_standard = ContextProjector::inspect(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        let breakdown_plan = ContextProjector::inspect(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &cfg,
        )
        .unwrap();
        assert_eq!(
            breakdown_plan.active_message_count,
            breakdown_standard.active_message_count
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn usage_anchor_fails_closed_on_missing_boundary_and_prompt_overrides() {
        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "BASE".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("question ".repeat(40))],
            },
        );
        let a1 = SessionEntry::new(
            Some(u1.id),
            30,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("answer")],
                usage: TokenUsage {
                    input_tokens: 1_200,
                    output_tokens: 30,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );
        for e in [root, u1, a1.clone()] {
            state.apply(e).unwrap();
        }

        // 基线：无 override 且无边界时使用 AnchoredUsage
        let baseline = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        assert_eq!(baseline.estimate_source, TokenEstimateSource::AnchoredUsage);

        // usage_anchor_after 指向不在当前分支的节点时必须 fail-closed 回退 Heuristic
        let missing_id = EntryId::new();
        let proj_missing = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig {
                usage_anchor_after: Some(missing_id),
                ..ProjectionConfig::default()
            },
        )
        .unwrap();
        assert_eq!(proj_missing.estimate_source, TokenEstimateSource::Heuristic);

        // system_prompt_override / system_prompt_suffix 生效且无新锚点时必须回退 Heuristic
        for cfg in [
            ProjectionConfig {
                system_prompt_override: Some("OVERRIDE".to_owned()),
                ..ProjectionConfig::default()
            },
            ProjectionConfig {
                system_prompt_suffix: Some("EXTRA".to_owned()),
                ..ProjectionConfig::default()
            },
        ] {
            let proj = ContextProjector::project(
                &state,
                &ToolRegistry::new(),
                &ContextBudget::default(),
                &HeuristicTokenEstimator,
                &cfg,
            )
            .unwrap();
            assert_eq!(proj.estimate_source, TokenEstimateSource::Heuristic);
        }

        // 在 override 边界之后产生新的 AssistantMessage 后恢复 AnchoredUsage
        let u2 = SessionEntry::new(
            Some(a1.id),
            40,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("follow up")],
            },
        );
        let a2 = SessionEntry::new(
            Some(u2.id),
            50,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("new answer")],
                usage: TokenUsage {
                    input_tokens: 1_400,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );
        state.apply(u2).unwrap();
        state.apply(a2).unwrap();
        let proj_reanchored = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig {
                system_prompt_override: Some("OVERRIDE".to_owned()),
                usage_anchor_after: Some(a1.id),
                ..ProjectionConfig::default()
            },
        )
        .unwrap();
        assert_eq!(
            proj_reanchored.estimate_source,
            TokenEstimateSource::AnchoredUsage
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn consecutive_assistant_messages_with_thinking_insert_continue_boundary() {
        let mut state = SessionState::new(SessionId::new());
        let turn_id = TurnId::new();
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("finish all todos")],
            },
        );
        // 第 1 条助手消息（如 MaxTokens 续写或 todo_nudge 前落盘）含 Thinking + Text
        let a1 = SessionEntry::new(
            Some(u1.id),
            30,
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![
                    ContentBlock::Thinking {
                        text: "step 1 thought".to_owned(),
                        signature: Some("sig_1".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::text("partial part 1"),
                ],
                usage: TokenUsage::default(),
                stop_reason: StopReason::MaxTokens,
            },
        );
        // 第 2 条紧邻助手消息（因 todo_nudge 或 MaxTokens 续写）再次含 Thinking + Text
        let a2 = SessionEntry::new(
            Some(a1.id),
            40,
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![
                    ContentBlock::Thinking {
                        text: "step 2 thought".to_owned(),
                        signature: Some("sig_2".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::text("finished part 2"),
                ],
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
        );
        // 第 3 条紧邻助手消息含 RedactedThinking + Text
        let a3 = SessionEntry::new(
            Some(a2.id),
            50,
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![
                    ContentBlock::Thinking {
                        text: String::new(),
                        signature: Some("redacted_sig".to_owned()),
                        redacted: true,
                    },
                    ContentBlock::text("todo wrap-up"),
                ],
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
        );

        let all = [root, u1, a1, a2, a3];
        for entry in &all {
            state.apply(entry.clone()).unwrap();
        }

        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();

        let roles: Vec<Role> = projected.request.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![
                Role::User,
                Role::Assistant,
                Role::User,
                Role::Assistant,
                Role::User,
                Role::Assistant,
            ]
        );
        assert_eq!(
            projected.request.messages[2],
            Message::user_text("Continue.")
        );
        assert_eq!(
            projected.request.messages[4],
            Message::user_text("Continue.")
        );

        // Cache-Warm 前缀投影必须与主投影完全一致
        let slice_msgs = project_messages_slice(&all, None, &[]);
        assert_eq!(slice_msgs, projected.request.messages);
    }

    #[test]
    fn project_messages_slice_matches_context_projector_with_pre_checkpoint_todos() {
        let mut state = SessionState::new(SessionId::new());
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("start")],
            },
        );
        let todos = vec![TodoItem {
            id: "T1".to_owned(),
            content: "Audit prompt cache prefix".to_owned(),
            status: TodoStatus::InProgress,
        }];
        let todo_entry = SessionEntry::new(
            Some(u1.id),
            25,
            EntryPayload::TodoListUpdated {
                items: todos.clone(),
            },
        );
        let cp = SessionEntry::new(
            Some(todo_entry.id),
            30,
            EntryPayload::CompactionCheckpoint {
                summary: "Compacted turn 1".to_owned(),
                covers_up_to: todo_entry.id,
                original_entry_count: 2,
                estimated_tokens: 20,
                usage: TokenUsage::default(),
            },
        );
        let u2 = SessionEntry::new(
            Some(cp.id),
            40,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("continue work")],
            },
        );
        for e in [&root, &u1, &todo_entry, &cp, &u2] {
            state.apply(e.clone()).unwrap();
        }

        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();

        // plan_compaction 只会传入 [cp, u2]，需借助 pre_checkpoint_todos 还原与主请求完全一致的首条消息
        let slice_msgs = project_messages_slice(&[cp, u2], None, &todos);
        assert_eq!(slice_msgs, projected.request.messages);
        assert!(format!("{:?}", slice_msgs[0]).contains("[Active Todo List]"));
        assert!(format!("{:?}", slice_msgs[0]).contains("Audit prompt cache prefix"));
    }
}
