//! Token 预算控制与启发式/锚点校准 Token 估算。

use medal_protocol::{ContentBlock, Message, ToolOutputBlock, ToolSpec};

use crate::ports::{CacheTtl, ModelRequest, ThinkingConfig};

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
    /// 估算锚点尾部或状态栏分项。默认构造与历史版本一致的空白请求，便于自定义估算器兼容。
    fn estimate_parts(
        &self,
        system_prompt: &str,
        tools: &[ToolSpec],
        messages: &[Message],
        max_tokens: u32,
    ) -> u64 {
        self.estimate_request(&ModelRequest {
            model: String::new(),
            system_prompt: system_prompt.to_owned(),
            messages: messages.to_vec(),
            tools: tools.to_vec(),
            max_tokens,
            temperature: None,
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        })
    }

    /// 只有对相同请求始终给出相同结果的估算器才允许复用状态栏统计。
    fn cacheable(&self) -> bool {
        false
    }

    /// 内部快速路径标记：仅内置 [`HeuristicTokenEstimator`] 返回 `true`，允许投影与状态检视复用零拷贝启发式累加。
    #[doc(hidden)]
    fn is_builtin_heuristic(&self) -> bool {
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

    fn is_builtin_heuristic(&self) -> bool {
        true
    }

    fn estimate_text(&self, text: &str) -> u64 {
        let bytes = text.as_bytes();
        if bytes.is_ascii() {
            return (bytes.len() as u64).div_ceil(4);
        }
        let mut ascii_chars: u64 = 0;
        let mut non_ascii_chars: u64 = 0;
        // 合法 UTF-8 中：ASCII 字节为 `b < 0x80`，多字节字符首字节为 `b >= 0xC0`，续字节为 `0x80..=0xBF`。
        // 分 255 字节块做 `u8` 无分支累加可自动向量化且绝不溢出，结果与 `chars()` 逐位等价。
        for chunk in bytes.chunks(255) {
            let mut ascii_chunk = 0u8;
            let mut non_ascii_chunk = 0u8;
            for &b in chunk {
                ascii_chunk += u8::from(b < 0x80);
                non_ascii_chunk += u8::from(b >= 0xC0);
            }
            ascii_chars = ascii_chars.saturating_add(u64::from(ascii_chunk));
            non_ascii_chars = non_ascii_chars.saturating_add(u64::from(non_ascii_chunk));
        }
        // 向上取整估算：ceil(ascii / 4) + ceil(non_ascii * 2 / 3)
        let ascii_tokens = ascii_chars.saturating_add(3) / 4;
        let non_ascii_tokens = non_ascii_chars.saturating_mul(2).saturating_add(2) / 3;
        ascii_tokens.saturating_add(non_ascii_tokens)
    }

    fn estimate_request(&self, request: &ModelRequest) -> u64 {
        self.estimate_parts(
            &request.system_prompt,
            &request.tools,
            &request.messages,
            request.max_tokens,
        )
    }

    fn estimate_parts(
        &self,
        system_prompt: &str,
        tools: &[ToolSpec],
        messages: &[Message],
        _max_tokens: u32,
    ) -> u64 {
        let mut total = Self::estimate_system_prompt_tokens(system_prompt);

        for tool in tools {
            total = total.saturating_add(self.estimate_tool_spec(tool));
        }

        for msg in messages {
            total = total.saturating_add(Self::estimate_blocks_message_tokens(&msg.content));
        }

        total
    }
}

impl HeuristicTokenEstimator {
    pub(crate) fn estimate_system_prompt_tokens(system_prompt: &str) -> u64 {
        Self.estimate_text(system_prompt).saturating_add(16)
    }

    pub(crate) fn estimate_tool_spec_tokens(spec: &ToolSpec) -> u64 {
        Self.estimate_tool_spec(spec)
    }

    pub(crate) fn estimate_block_tokens(block: &ContentBlock) -> u64 {
        Self.estimate_block(block)
    }

    pub(crate) fn estimate_blocks_message_tokens(blocks: &[ContentBlock]) -> u64 {
        // 每条消息角色/结构包装的固定 Token 开销
        let mut total = 6u64;
        for block in blocks {
            total = total.saturating_add(Self.estimate_block(block));
        }
        total
    }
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

pub(super) fn calibrate_with_anchor(
    prefix_tokens: u64,
    delta_after_anchor: u64,
    actual_anchor_input: u64,
) -> (u64, TokenEstimateSource) {
    let heuristic_total = prefix_tokens.saturating_add(delta_after_anchor);
    // 防御异常兼容网关或测试桩返回缺失 cached_tokens 的极小数值（低于启发式一半时安全回退启发式）
    if actual_anchor_input < prefix_tokens / 2 {
        return (heuristic_total, TokenEstimateSource::Heuristic);
    }
    let calibrated = actual_anchor_input.saturating_add(delta_after_anchor);
    (calibrated, TokenEstimateSource::AnchoredUsage)
}

pub(super) fn estimate_request_with_anchor(
    request: &ModelRequest,
    cached_tools_tokens: Option<u64>,
    usage_anchor: Option<(usize, u64)>,
    estimator: &dyn TokenEstimator,
) -> (u64, TokenEstimateSource) {
    if estimator.is_builtin_heuristic() {
        let sys_tokens =
            HeuristicTokenEstimator::estimate_system_prompt_tokens(&request.system_prompt);
        let tools_tokens = cached_tools_tokens.unwrap_or_else(|| {
            request.tools.iter().fold(0u64, |acc, spec| {
                acc.saturating_add(HeuristicTokenEstimator::estimate_tool_spec_tokens(spec))
            })
        });
        let base_prefix = sys_tokens.saturating_add(tools_tokens);
        if let Some((anchor_msg_idx, actual_anchor_input)) = usage_anchor
            && anchor_msg_idx <= request.messages.len()
        {
            let prefix_msgs = request.messages[..anchor_msg_idx]
                .iter()
                .fold(0u64, |acc, msg| {
                    acc.saturating_add(HeuristicTokenEstimator::estimate_blocks_message_tokens(
                        &msg.content,
                    ))
                });
            let delta_after_anchor =
                request.messages[anchor_msg_idx..]
                    .iter()
                    .fold(0u64, |acc, msg| {
                        acc.saturating_add(HeuristicTokenEstimator::estimate_blocks_message_tokens(
                            &msg.content,
                        ))
                    });
            return calibrate_with_anchor(
                base_prefix.saturating_add(prefix_msgs),
                delta_after_anchor,
                actual_anchor_input,
            );
        }
        let all_msgs = request.messages.iter().fold(0u64, |acc, msg| {
            acc.saturating_add(HeuristicTokenEstimator::estimate_blocks_message_tokens(
                &msg.content,
            ))
        });
        return (
            base_prefix.saturating_add(all_msgs),
            TokenEstimateSource::Heuristic,
        );
    }

    let heuristic_total = estimator.estimate_request(request);
    let Some((anchor_msg_idx, actual_anchor_input)) = usage_anchor else {
        return (heuristic_total, TokenEstimateSource::Heuristic);
    };
    if anchor_msg_idx > request.messages.len() {
        return (heuristic_total, TokenEstimateSource::Heuristic);
    }

    let base_overhead = estimator.estimate_parts("", &[], &[], request.max_tokens);
    let suffix_est = estimator.estimate_parts(
        "",
        &[],
        &request.messages[anchor_msg_idx..],
        request.max_tokens,
    );
    let delta_after_anchor = suffix_est.saturating_sub(base_overhead);
    let heuristic_prefix = heuristic_total.saturating_sub(delta_after_anchor);
    calibrate_with_anchor(heuristic_prefix, delta_after_anchor, actual_anchor_input)
}

pub(super) fn estimate_prefix_breakdown(
    request: &ModelRequest,
    has_checkpoint: bool,
    estimator: &dyn TokenEstimator,
) -> (u64, u64, u64) {
    let measure = |tools: &[ToolSpec], messages: &[Message]| {
        estimator.estimate_parts(&request.system_prompt, tools, messages, request.max_tokens)
    };
    let sys_tokens = measure(&[], &[]);
    let tools_tokens = measure(&request.tools, &[]).saturating_sub(sys_tokens);
    let summary_tokens = if has_checkpoint && !request.messages.is_empty() {
        measure(&[], &request.messages[..1]).saturating_sub(sys_tokens)
    } else {
        0
    };

    (sys_tokens, tools_tokens, summary_tokens)
}
