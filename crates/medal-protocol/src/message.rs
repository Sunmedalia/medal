//! 厂商无关的标准对话 IR（Canonical IR）：消息、内容块、Token 计费与停止原因。
//!
//! # 设计要点
//! - 各家 LLM 厂商（Anthropic Messages / OpenAI Chat / Responses）线协议差异很大，
//!   本模块定义统一标准结构，由上层 `medal-provider` 负责双向转换，避免厂商细节渗透进内核。
//! - 显式在 [`ContentBlock::Thinking`] 中保留 `signature` 与 `redacted` 字段，确保多轮工具调用时
//!   能够无损回传 Anthropic 等厂商要求的推理加密签名。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::ToolCallId;

/// 投影到模型请求中的对话角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// 系统提示词角色。
    System,
    /// 终端用户或系统注入的合成上下文消息（例如压缩摘要）。
    User,
    /// 模型生成的助手回复。
    Assistant,
    /// 回传给模型的工具执行结果。
    Tool,
}

/// 多模态媒体数据来源：支持内联 Base64、外置内容寻址 Blob 引用（防 JSONL 膨胀）与远端 URL。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source_type", rename_all = "snake_case")]
pub enum MediaSource {
    /// 内联标准 Base64 编码字节数据（适合小图或即时传输）。
    Base64 {
        /// 标准 Base64 字符串（不含 `data:...;base64,` 前缀）。
        data: String,
    },
    /// 外置内容寻址 Blob 引用，避免将数 MB 图片/PDF 重复写入 JSONL 会话日志。
    BlobRef {
        /// 内容哈希标识（通常为 SHA-256 十六进制串）。
        blob_id: String,
        /// 原始未编码字节长度（用于上下文 Token 估算与 UI 展示）。
        byte_len: usize,
        /// 可选本地落盘文件路径，供 Provider 适配器按需读取还原字节。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// 远端 HTTP(S) 媒体地址。
    Url {
        /// 完整 URL 字符串。
        url: String,
    },
}

impl MediaSource {
    /// 估算原始未编码字节长度（用于 Token 估算与界面尺寸展示）。
    pub fn approx_byte_len(&self) -> usize {
        match self {
            Self::Base64 { data } => (data.len() / 4).saturating_mul(3),
            Self::BlobRef { byte_len, .. } => *byte_len,
            Self::Url { url } => url.len(),
        }
    }
}

/// 工具结果中的结构化输出片段。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolOutputBlock {
    /// 普通 UTF-8 文本输出。
    Text {
        /// 工具输出正文。
        text: String,
    },
    /// 图片输出块（例如 `read_file` 读取截图或 `.ipynb` 单元格图表）。
    Image {
        /// MIME 类型（如 `"image/png"`、`"image/jpeg"`、`"image/webp"`、`"image/gif"`）。
        media_type: String,
        /// 图片字节来源（内联 Base64 或外置 Blob 引用）。
        source: MediaSource,
        /// 可选替代描述文本（用于纯文本降级与终端预览）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt_text: Option<String>,
    },
    /// 结构化文档/资源输出块（例如 PDF、Jupyter Notebook 等富媒体资源）。
    Resource {
        /// 资源标识或工作区相对路径。
        uri: String,
        /// MIME 类型（如 `"application/pdf"`、`"application/x-ipynb+json"`）。
        media_type: String,
        /// 可选资源标题。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// 可选结构化提取文本（供不支持原生二进制文档的模型消费）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// 可选原始二进制文档载荷（内联 Base64 或外置 Blob 引用）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<MediaSource>,
    },
    /// 当原始输出超过上下文安全上限并被截断/落盘时插入的提示块，防止单次大输出撑爆上下文窗口。
    TruncatedNotice {
        /// 工具产生的原始总字节数。
        original_bytes: usize,
        /// 保留在上下文中的字节数。
        kept_bytes: usize,
        /// 若完整输出已落盘到临时文件，记录其路径供模型按需分段读取。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spill_path: Option<String>,
    },
}

impl ToolOutputBlock {
    /// 构造纯文本工具输出块的快捷方法。
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// 构造内联 Base64 图片工具输出块的快捷方法。
    pub fn image_base64(
        media_type: impl Into<String>,
        data: impl Into<String>,
        alt_text: Option<String>,
    ) -> Self {
        Self::Image {
            media_type: media_type.into(),
            source: MediaSource::Base64 { data: data.into() },
            alt_text,
        }
    }

    /// 构造结构化资源输出块的快捷方法。
    pub fn resource(
        uri: impl Into<String>,
        media_type: impl Into<String>,
        title: Option<String>,
        text: Option<String>,
        source: Option<MediaSource>,
    ) -> Self {
        Self::Resource {
            uri: uri.into(),
            media_type: media_type.into(),
            title,
            text,
            source,
        }
    }
}

/// 标准内容块枚举，统一表达文本、多模态图片/文档、带签名推理思考、工具调用与工具结果。
///
/// 采用 `#[non_exhaustive]` 预留未来扩展，避免破坏下游外部库匹配。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// 纯文本内容。
    Text {
        /// UTF-8 文本正文。
        text: String,
    },
    /// 图片内容块（支持用户 `@screenshot.png`、剪贴板粘贴或工具多模态注入）。
    Image {
        /// MIME 类型（如 `"image/png"`、`"image/jpeg"`、`"image/webp"`、`"image/gif"`）。
        media_type: String,
        /// 图片数据来源（Base64 / 外置 `BlobRef` / URL）。
        source: MediaSource,
        /// 可选视觉解析细节档位（如 `"low"` / `"high"` / `"auto"`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// 文档内容块（如 PDF、结构化 Notebook 或富媒体附件）。
    Document {
        /// MIME 类型（如 `"application/pdf"`）。
        media_type: String,
        /// 文档数据来源（Base64 / 外置 `BlobRef` / URL）。
        source: MediaSource,
        /// 可选文档标题或文件名。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// 可选提取出的纯文本内容（供仅支持文本的模型降级消费）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extracted_text: Option<String>,
    },
    /// 模型推理 / 思考块，完整保留厂商加密签名以便后续轮次合法回传。
    Thinking {
        /// 可读思考内容（当 `redacted` 为 `true` 时可能为空）。
        text: String,
        /// 厂商下发的思考签名（如 Anthropic Extended Thinking 的 `signature`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// 厂商是否对思考正文进行了脱敏隐藏。
        #[serde(default)]
        redacted: bool,
    },
    /// 模型请求调用已注册的工具。
    ToolUse {
        /// 厂商分配的工具调用关联 ID。
        id: ToolCallId,
        /// 目标工具名称。
        name: String,
        /// 结构化 JSON 参数。
        input: Value,
    },
    /// 与先前 [`ContentBlock::ToolUse`] 一一对应的工具执行结果。
    ToolResult {
        /// 关联来源 [`ContentBlock::ToolUse`] 的调用 ID。
        tool_use_id: ToolCallId,
        /// 工具或拦截管线产出的结构化输出块。
        content: Vec<ToolOutputBlock>,
        /// 是否表示模型可自纠错的错误结果（如参数错误、文件不存在、审批被拒）。
        #[serde(default)]
        is_error: bool,
    },
}

impl ContentBlock {
    /// 构造 [`ContentBlock::Text`] 的快捷方法。
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// 构造内联 Base64 图片 [`ContentBlock::Image`] 的快捷方法。
    pub fn image_base64(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Image {
            media_type: media_type.into(),
            source: MediaSource::Base64 { data: data.into() },
            detail: None,
        }
    }

    /// 构造文档 [`ContentBlock::Document`] 的快捷方法。
    pub fn document_base64(
        media_type: impl Into<String>,
        data: impl Into<String>,
        title: Option<String>,
        extracted_text: Option<String>,
    ) -> Self {
        Self::Document {
            media_type: media_type.into(),
            source: MediaSource::Base64 { data: data.into() },
            title,
            extracted_text,
        }
    }

    /// 构造包含单段文本的 [`ContentBlock::ToolResult`] 快捷方法。
    pub fn tool_result_text(
        tool_use_id: ToolCallId,
        text: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_use_id,
            content: vec![ToolOutputBlock::text(text)],
            is_error,
        }
    }
}

/// 投影后准备发送给模型的单条标准对话消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// 消息角色。
    pub role: Role,
    /// 组成该消息的有序内容块列表。
    pub content: Vec<ContentBlock>,
}

impl Message {
    /// 显式指定角色与内容块构造消息。
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self { role, content }
    }

    /// 构造纯文本用户消息。
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::text(text)])
    }

    /// 构造助手回复消息。
    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::Assistant, content)
    }

    /// 构造工具结果消息。
    pub fn tool_results(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::Tool, content)
    }
}

/// Token 消耗统计，显式拆分常规输入、输出以及 Prompt Cache 命中/写入量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// 未命中缓存的新增输入 Token 数。
    #[serde(default)]
    pub input_tokens: u64,
    /// 模型生成的输出 Token 数（含计入输出的推理 Token）。
    #[serde(default)]
    pub output_tokens: u64,
    /// 命中厂商 Prompt Cache 读取的 Token 数。
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// 写入厂商 Prompt Cache 的 Token 数。
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    /// 返回本次请求消耗的总输入 Token（未缓存 + 缓存读取 + 缓存写入）。
    pub const fn total_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// 返回输入与输出合计总 Token 数。
    pub const fn total_tokens(&self) -> u64 {
        self.total_input_tokens().saturating_add(self.output_tokens)
    }

    /// 若所有 Token 计数均为 0 则返回 `true`。
    pub const fn is_empty(&self) -> bool {
        self.total_tokens() == 0
    }

    /// 以饱和加法累加另一份 [`TokenUsage`]，防止极端长会话发生整数溢出。
    pub fn accumulate(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
    }
}

/// 归一化后的模型生成 / Turn 终止原因。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// 模型自然完成回复。
    EndTurn,
    /// 模型因发出工具调用而暂停，等待工具结果回传。
    ToolUse,
    /// 输出触及配置的 `max_tokens` 上限。
    MaxTokens,
    /// 命中预设停止序列。
    StopSequence,
    /// 模型因安全或内容合规边界拒绝继续作答（例如 Anthropic `refusal`、OpenAI `content_filter`）。
    Refusal,
    /// 服务端内部多步工具循环触及单轮迭代上限而暂停，需回传上下文由模型续跑（例如 Anthropic `pause_turn`）。
    PauseTurn,
    /// 单轮 Turn 触及配置的最大推理迭代步数上限（`max_turn_steps`）。
    MaxSteps,
    /// 本轮因运行时错误而失败，具体错误见对应的 `AgentEvent::Error`。
    Failed,
    /// 被调用方主动取消或超时中断。
    Cancelled,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn content_blocks_round_trip_with_tag() {
        let call_id = ToolCallId::new("call_42").unwrap();
        let msg = Message::assistant(vec![
            ContentBlock::Thinking {
                text: "analyzing".to_owned(),
                signature: Some("sig_xyz".to_owned()),
                redacted: false,
            },
            ContentBlock::ToolUse {
                id: call_id.clone(),
                name: "read_file".to_owned(),
                input: json!({ "path": "Cargo.toml" }),
            },
        ]);

        let raw = serde_json::to_string(&msg).unwrap();
        assert!(raw.contains(r#""type":"thinking""#));
        assert!(raw.contains(r#""type":"tool_use""#));

        let decoded: Message = serde_json::from_str(&raw).unwrap();
        assert_eq!(msg, decoded);

        let result = ContentBlock::tool_result_text(call_id, "ok", false);
        let result_json = serde_json::to_string(&result).unwrap();
        let decoded_result: ContentBlock = serde_json::from_str(&result_json).unwrap();
        assert_eq!(result, decoded_result);
    }

    #[test]
    fn token_usage_accumulates_saturating() {
        let mut total = TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 800,
            cache_write_tokens: 200,
        };
        assert_eq!(total.total_input_tokens(), 1100);
        assert_eq!(total.total_tokens(), 1150);

        total.accumulate(&TokenUsage {
            input_tokens: u64::MAX,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        });
        assert_eq!(total.input_tokens, u64::MAX);
        assert_eq!(total.output_tokens, 60);
    }

    #[test]
    fn stop_reason_refusal_and_pause_turn_round_trip() {
        let refusal = serde_json::to_string(&StopReason::Refusal).unwrap();
        assert_eq!(refusal, r#""refusal""#);
        assert_eq!(
            serde_json::from_str::<StopReason>(&refusal).unwrap(),
            StopReason::Refusal
        );

        let pause = serde_json::to_string(&StopReason::PauseTurn).unwrap();
        assert_eq!(pause, r#""pause_turn""#);
        assert_eq!(
            serde_json::from_str::<StopReason>(&pause).unwrap(),
            StopReason::PauseTurn
        );

        let max_steps = serde_json::to_string(&StopReason::MaxSteps).unwrap();
        assert_eq!(max_steps, r#""max_steps""#);
        assert_eq!(
            serde_json::from_str::<StopReason>(&max_steps).unwrap(),
            StopReason::MaxSteps
        );
    }
}
