use std::borrow::Cow;

use medal_core::{CacheTtl, ModelRequest, ThinkingMode};
use medal_protocol::{ContentBlock, Role};
use serde::Serialize;
use serde_json::{Value, json};

use super::AnthropicConfig;
use super::compat::{
    allows_extended_cache_ttl, is_legacy_2023_api_version, normalize_anthropic_effort,
};
use crate::http::{
    NormalizedToolInput, estimate_request_json_capacity, normalize_tool_use_input,
    render_tool_output_text, render_tool_output_text_cow, resolve_media_to_base64,
    resolve_media_to_base64_cow, serialize_json_with_capacity,
};

struct WireMessage {
    role: &'static str,
    blocks: Vec<Value>,
}

fn is_ephemeral_system_reminder_block(block: &Value) -> bool {
    block["type"].as_str() == Some("text")
        && block["text"]
            .as_str()
            .is_some_and(|t| t.trim_start().starts_with("<system_reminder>"))
}

fn is_thinking_block(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("thinking" | "redacted_thinking")
    )
}

fn is_cacheable_block(block: &Value) -> bool {
    !is_thinking_block(block)
}

fn place_user_cache_breakpoint(
    wire_msgs: &mut [WireMessage],
    ttl: CacheTtl,
    allow_extended_ttl: bool,
) {
    let Some(last_user_idx) = wire_msgs.iter().rposition(|m| m.role == "user") else {
        return;
    };

    let last_is_reminder = wire_msgs[last_user_idx]
        .blocks
        .last()
        .is_some_and(is_ephemeral_system_reminder_block);

    if !last_is_reminder {
        if let Some(last_block) = wire_msgs[last_user_idx].blocks.last_mut() {
            attach_cache_control(last_block, ttl, allow_extended_ttl);
        }
        return;
    }

    // 跳过末尾临时注入的 `<system_reminder>` 块，将断点精准放在紧邻其前的稳定内容块上，
    // 保障 `/plan` 多步工具循环实现 100% 消息级 Prompt Cache 命中。
    if let Some(target_block) = wire_msgs[last_user_idx]
        .blocks
        .iter_mut()
        .rev()
        .skip_while(|b| is_ephemeral_system_reminder_block(b))
        .find(|b| is_cacheable_block(b))
    {
        attach_cache_control(target_block, ttl, allow_extended_ttl);
        return;
    }

    // 若最后一条 user 消息仅包含 `<system_reminder>`，回退到前一条消息的最后一个可缓存内容块。
    for prev_msg in wire_msgs[..last_user_idx].iter_mut().rev() {
        if let Some(target_block) = prev_msg
            .blocks
            .iter_mut()
            .rev()
            .find(|b| is_cacheable_block(b))
        {
            attach_cache_control(target_block, ttl, allow_extended_ttl);
            return;
        }
    }
}

/// 将标准 [`ModelRequest`] 转换为 Anthropic Messages API JSON 请求体。
pub(crate) fn build_request_body(request: &ModelRequest, config: &AnthropicConfig) -> Value {
    let allow_extended_ttl = allows_extended_cache_ttl(config);
    let mut wire_msgs: Vec<WireMessage> = Vec::new();
    for msg in &request.messages {
        let (wire_role, blocks) = convert_message(msg, config.allow_unsigned_thinking);
        if blocks.is_empty() {
            continue;
        }
        // 设计意图：合并连续同角色消息（如 ToolResult 后紧跟用户 Steer 插话），满足 Anthropic 交替约束；
        // 但若连续两条 assistant 消息合并会把 `thinking`/`redacted_thinking` 置于非思考块之后，
        // 则插入最小合成 user 消息保持角色交替与 Anthropic thinking 块前置不变量（避免 HTTP 400）。
        if wire_msgs.last().is_some_and(|prev| prev.role == wire_role) {
            let breaks_thinking_order = wire_role == "assistant"
                && wire_msgs
                    .last()
                    .is_some_and(|prev| prev.blocks.iter().any(|b| !is_thinking_block(b)))
                && blocks.iter().any(is_thinking_block);
            if breaks_thinking_order {
                wire_msgs.push(WireMessage {
                    role: "user",
                    blocks: vec![json!({ "type": "text", "text": "Continue." })],
                });
                wire_msgs.push(WireMessage {
                    role: wire_role,
                    blocks,
                });
            } else if let Some(prev) = wire_msgs.last_mut() {
                prev.blocks.extend(blocks);
            }
        } else {
            wire_msgs.push(WireMessage {
                role: wire_role,
                blocks,
            });
        }
    }

    if request.enable_prompt_cache {
        place_user_cache_breakpoint(&mut wire_msgs, request.cache_ttl, allow_extended_ttl);
    }

    let messages_json: Vec<Value> = wire_msgs
        .into_iter()
        .map(|m| json!({ "role": m.role, "content": m.blocks }))
        .collect();

    let mut root = serde_json::Map::new();
    root.insert("model".to_owned(), json!(request.model));
    root.insert("max_tokens".to_owned(), json!(request.max_tokens));
    root.insert("stream".to_owned(), json!(true));
    root.insert("messages".to_owned(), Value::Array(messages_json));

    append_system_and_tools(&mut root, request, allow_extended_ttl);
    append_thinking_and_sampling(&mut root, request, config);

    Value::Object(root)
}

fn append_system_and_tools(
    root: &mut serde_json::Map<String, Value>,
    request: &ModelRequest,
    allow_extended_ttl: bool,
) {
    if !request.system_prompt.is_empty() {
        let sys_val = if request.enable_prompt_cache {
            json!([{
                "type": "text",
                "text": request.system_prompt,
                "cache_control": cache_control_value(request.cache_ttl, allow_extended_ttl)
            }])
        } else {
            json!(request.system_prompt)
        };
        root.insert("system".to_owned(), sys_val);
    }

    if !request.tools.is_empty() {
        let mut tools_json: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "input_schema": spec.input_schema,
                })
            })
            .collect();
        if request.enable_prompt_cache
            && let Some(last_tool) = tools_json.last_mut()
        {
            attach_cache_control(last_tool, request.cache_ttl, allow_extended_ttl);
        }
        root.insert("tools".to_owned(), Value::Array(tools_json));
    }
}

fn append_thinking_and_sampling(
    root: &mut serde_json::Map<String, Value>,
    request: &ModelRequest,
    config: &AnthropicConfig,
) {
    let is_legacy = is_legacy_2023_api_version(&config.api_version);

    match request.thinking.mode {
        ThinkingMode::Adaptive { display } => {
            // 2023-06-01 不支持 thinking.type: "adaptive"，降级时必须剥离避免 HTTP 400。
            if !is_legacy {
                root.insert(
                    "thinking".to_owned(),
                    json!({
                        "type": "adaptive",
                        "display": display.as_str()
                    }),
                );
            }
        }
        ThinkingMode::Budget { budget_tokens } => {
            // Anthropic 强制要求 1024 <= budget_tokens < max_tokens；若 max_tokens <= 1024 则省略 thinking 防 400。
            if request.max_tokens > 1_024 {
                let max_budget = request.max_tokens - 1;
                let budget = budget_tokens.clamp(1_024, max_budget);
                root.insert(
                    "thinking".to_owned(),
                    json!({ "type": "enabled", "budget_tokens": budget }),
                );
            }
        }
        // 设计意图：Claude 5.6 思考常开，传入 {"type": "disabled"} 会返回 HTTP 400，故省略即可。
        ThinkingMode::Disabled => {}
    }

    if !is_legacy && let Some(effort) = request.thinking.effort {
        root.insert(
            "output_config".to_owned(),
            json!({ "effort": normalize_anthropic_effort(effort) }),
        );
    }

    // 设计意图：2026-10-21 协议全局禁传采样参数；传统版本在开启 thinking 时同样必须省略 temperature。
    if !config.omit_temperature
        && !root.contains_key("thinking")
        && let Some(temp) = request.temperature
    {
        root.insert("temperature".to_owned(), json!(temp));
    }
}

fn convert_message(
    msg: &medal_protocol::Message,
    allow_unsigned_thinking: bool,
) -> (&'static str, Vec<Value>) {
    let wire_role = match msg.role {
        Role::Assistant => "assistant",
        Role::System | Role::User | Role::Tool => "user",
    };

    let mut blocks = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                blocks.push(json!({ "type": "text", "text": text }));
            }
            ContentBlock::Image {
                media_type, source, ..
            } => {
                if let Some(block) = encode_anthropic_image(media_type, source) {
                    blocks.push(block);
                }
            }
            ContentBlock::Document {
                media_type,
                source,
                title,
                extracted_text,
            } => {
                if let Some(block) = encode_anthropic_document(
                    media_type,
                    source,
                    title.as_deref(),
                    extracted_text.as_deref(),
                ) {
                    blocks.push(block);
                }
            }
            ContentBlock::Thinking {
                text,
                signature,
                redacted,
            } => {
                if *redacted {
                    blocks.push(json!({
                        "type": "redacted_thinking",
                        "data": signature.as_deref().unwrap_or_default()
                    }));
                } else if let Some(sig) = signature {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": text,
                        "signature": sig
                    }));
                } else if allow_unsigned_thinking && !text.is_empty() {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": text
                    }));
                }
            }
            ContentBlock::ToolUse { id, name, input } => {
                // Anthropic 严格要求 tool_use.input 必须为 JSON object；共享辅助函数包装非法值防 400 死锁。
                let wire_input = normalize_tool_use_input(input);
                blocks.push(json!({
                    "type": "tool_use",
                    "id": id.as_str(),
                    "name": name,
                    "input": wire_input.as_ref()
                }));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let wire_content = encode_anthropic_tool_result_content(content);
                blocks.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id.as_str(),
                    "content": wire_content,
                    "is_error": is_error
                }));
            }
            _ => {}
        }
    }

    (wire_role, blocks)
}

fn encode_anthropic_image(media_type: &str, source: &medal_protocol::MediaSource) -> Option<Value> {
    match source {
        medal_protocol::MediaSource::Url { url } => Some(json!({
            "type": "image",
            "source": { "type": "url", "url": url }
        })),
        other => resolve_media_to_base64(other).map(|data| {
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type,
                    "data": data
                }
            })
        }),
    }
}

fn encode_anthropic_document(
    media_type: &str,
    source: &medal_protocol::MediaSource,
    title: Option<&str>,
    extracted_text: Option<&str>,
) -> Option<Value> {
    if media_type.eq_ignore_ascii_case("application/pdf")
        && let Some(data) = resolve_media_to_base64(source)
    {
        let mut obj = serde_json::Map::new();
        obj.insert("type".to_owned(), json!("document"));
        obj.insert(
            "source".to_owned(),
            json!({
                "type": "base64",
                "media_type": "application/pdf",
                "data": data
            }),
        );
        if let Some(t) = title {
            obj.insert("title".to_owned(), json!(t));
        }
        return Some(Value::Object(obj));
    }
    extracted_text.map(|text| {
        let heading = title.unwrap_or(media_type);
        json!({ "type": "text", "text": format!("[Document: {heading}]\n{text}") })
    })
}

fn encode_anthropic_tool_result_content(blocks: &[medal_protocol::ToolOutputBlock]) -> Value {
    let has_media = blocks.iter().any(|b| {
        matches!(
            b,
            medal_protocol::ToolOutputBlock::Image { .. }
                | medal_protocol::ToolOutputBlock::Resource {
                    source: Some(_),
                    ..
                }
        )
    });
    if !has_media {
        return json!(render_tool_output_text(blocks));
    }
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            medal_protocol::ToolOutputBlock::Text { text } if !text.is_empty() => {
                parts.push(json!({ "type": "text", "text": text }));
            }
            medal_protocol::ToolOutputBlock::Image {
                media_type, source, ..
            } => {
                if let Some(img) = encode_anthropic_image(media_type, source) {
                    parts.push(img);
                }
            }
            medal_protocol::ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                source,
            } => {
                if let Some(src) = source
                    && let Some(doc) = encode_anthropic_document(
                        media_type,
                        src,
                        title.as_deref().or(Some(uri.as_str())),
                        text.as_deref(),
                    )
                {
                    parts.push(doc);
                } else if let Some(body) = text {
                    parts.push(json!({ "type": "text", "text": body }));
                }
            }
            medal_protocol::ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            } => {
                let notice =
                    render_tool_output_text(&[medal_protocol::ToolOutputBlock::TruncatedNotice {
                        original_bytes: *original_bytes,
                        kept_bytes: *kept_bytes,
                        spill_path: spill_path.clone(),
                    }]);
                parts.push(json!({ "type": "text", "text": notice }));
            }
            _ => {}
        }
    }
    Value::Array(parts)
}

fn cache_control_value(ttl: CacheTtl, allow_extended_ttl: bool) -> Value {
    match ttl {
        CacheTtl::Extended if allow_extended_ttl => {
            json!({ "type": "ephemeral", "ttl": "1h" })
        }
        CacheTtl::Standard | CacheTtl::Extended => json!({ "type": "ephemeral" }),
    }
}

fn attach_cache_control(val: &mut Value, ttl: CacheTtl, allow_extended_ttl: bool) {
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "cache_control".to_owned(),
            cache_control_value(ttl, allow_extended_ttl),
        );
    }
}

#[derive(Clone, Copy, Serialize)]
struct WireCacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<&'static str>,
}

const fn wire_cache_control(ttl: CacheTtl, allow_extended_ttl: bool) -> WireCacheControl {
    match ttl {
        CacheTtl::Extended if allow_extended_ttl => WireCacheControl {
            kind: "ephemeral",
            ttl: Some("1h"),
        },
        CacheTtl::Standard | CacheTtl::Extended => WireCacheControl {
            kind: "ephemeral",
            ttl: None,
        },
    }
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum WireImageSource<'a> {
    #[serde(rename = "url")]
    Url { url: &'a str },
    #[serde(rename = "base64")]
    Base64 {
        media_type: &'a str,
        data: Cow<'a, str>,
    },
}

#[derive(Serialize)]
struct WirePdfSource<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: &'static str,
    data: Cow<'a, str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireToolResultContent<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<WireBlock<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum WireBlock<'a> {
    #[serde(rename = "text")]
    Text {
        text: Cow<'a, str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
    #[serde(rename = "image")]
    Image {
        source: WireImageSource<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
    #[serde(rename = "document")]
    Document {
        source: WirePdfSource<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking {
        data: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: NormalizedToolInput<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: &'a str,
        content: WireToolResultContent<'a>,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
}

impl WireBlock<'_> {
    fn is_ephemeral_system_reminder(&self) -> bool {
        matches!(
            self,
            Self::Text { text, .. } if text.trim_start().starts_with("<system_reminder>")
        )
    }

    const fn is_thinking(&self) -> bool {
        matches!(self, Self::Thinking { .. } | Self::RedactedThinking { .. })
    }

    const fn is_cacheable(&self) -> bool {
        !self.is_thinking()
    }

    const fn set_cache_control(&mut self, cc: WireCacheControl) {
        match self {
            Self::Text { cache_control, .. }
            | Self::Image { cache_control, .. }
            | Self::Document { cache_control, .. }
            | Self::RedactedThinking { cache_control, .. }
            | Self::Thinking { cache_control, .. }
            | Self::ToolUse { cache_control, .. }
            | Self::ToolResult { cache_control, .. } => *cache_control = Some(cc),
        }
    }
}

#[derive(Serialize)]
struct WireBorrowedMessage<'a> {
    role: &'static str,
    content: Vec<WireBlock<'a>>,
}

#[derive(Serialize)]
struct WireSystemTextBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    cache_control: WireCacheControl,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireSystem<'a> {
    Plain(&'a str),
    Cached([WireSystemTextBlock<'a>; 1]),
}

#[derive(Serialize)]
struct WireTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<WireCacheControl>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum WireThinking {
    #[serde(rename = "adaptive")]
    Adaptive { display: &'static str },
    #[serde(rename = "enabled")]
    Enabled { budget_tokens: u32 },
}

#[derive(Serialize)]
struct WireOutputConfig {
    effort: &'static str,
}

#[derive(Serialize)]
struct WireAnthropicRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    messages: Vec<WireBorrowedMessage<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<WireSystem<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<WireTool<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<WireThinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<WireOutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

fn place_wire_user_cache_breakpoint(
    wire_msgs: &mut [WireBorrowedMessage<'_>],
    cc: WireCacheControl,
) {
    let Some(last_user_idx) = wire_msgs.iter().rposition(|m| m.role == "user") else {
        return;
    };

    let last_is_reminder = wire_msgs[last_user_idx]
        .content
        .last()
        .is_some_and(WireBlock::is_ephemeral_system_reminder);

    if !last_is_reminder {
        if let Some(last_block) = wire_msgs[last_user_idx].content.last_mut() {
            last_block.set_cache_control(cc);
        }
        return;
    }

    if let Some(target_block) = wire_msgs[last_user_idx]
        .content
        .iter_mut()
        .rev()
        .skip_while(|b| b.is_ephemeral_system_reminder())
        .find(|b| b.is_cacheable())
    {
        target_block.set_cache_control(cc);
        return;
    }

    for prev_msg in wire_msgs[..last_user_idx].iter_mut().rev() {
        if let Some(target_block) = prev_msg.content.iter_mut().rev().find(|b| b.is_cacheable()) {
            target_block.set_cache_control(cc);
            return;
        }
    }
}

fn encode_wire_image<'a>(
    media_type: &'a str,
    source: &'a medal_protocol::MediaSource,
) -> Option<WireBlock<'a>> {
    match source {
        medal_protocol::MediaSource::Url { url } => Some(WireBlock::Image {
            source: WireImageSource::Url { url: url.as_str() },
            cache_control: None,
        }),
        other => resolve_media_to_base64_cow(other).map(|data| WireBlock::Image {
            source: WireImageSource::Base64 { media_type, data },
            cache_control: None,
        }),
    }
}

fn encode_wire_document<'a>(
    media_type: &'a str,
    source: &'a medal_protocol::MediaSource,
    title: Option<&'a str>,
    extracted_text: Option<&'a str>,
) -> Option<WireBlock<'a>> {
    if media_type.eq_ignore_ascii_case("application/pdf")
        && let Some(data) = resolve_media_to_base64_cow(source)
    {
        return Some(WireBlock::Document {
            source: WirePdfSource {
                kind: "base64",
                media_type: "application/pdf",
                data,
            },
            title,
            cache_control: None,
        });
    }
    extracted_text.map(|text| {
        let heading = title.unwrap_or(media_type);
        WireBlock::Text {
            text: Cow::Owned(format!("[Document: {heading}]\n{text}")),
            cache_control: None,
        }
    })
}

fn encode_wire_tool_result_content(
    blocks: &[medal_protocol::ToolOutputBlock],
) -> WireToolResultContent<'_> {
    let has_media = blocks.iter().any(|b| {
        matches!(
            b,
            medal_protocol::ToolOutputBlock::Image { .. }
                | medal_protocol::ToolOutputBlock::Resource {
                    source: Some(_),
                    ..
                }
        )
    });
    if !has_media {
        return WireToolResultContent::Text(render_tool_output_text_cow(blocks));
    }
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            medal_protocol::ToolOutputBlock::Text { text } if !text.is_empty() => {
                parts.push(WireBlock::Text {
                    text: Cow::Borrowed(text.as_str()),
                    cache_control: None,
                });
            }
            medal_protocol::ToolOutputBlock::Image {
                media_type, source, ..
            } => {
                if let Some(img) = encode_wire_image(media_type, source) {
                    parts.push(img);
                }
            }
            medal_protocol::ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                source,
            } => {
                if let Some(src) = source
                    && let Some(doc) = encode_wire_document(
                        media_type,
                        src,
                        title.as_deref().or(Some(uri.as_str())),
                        text.as_deref(),
                    )
                {
                    parts.push(doc);
                } else if let Some(body) = text {
                    parts.push(WireBlock::Text {
                        text: Cow::Borrowed(body.as_str()),
                        cache_control: None,
                    });
                }
            }
            medal_protocol::ToolOutputBlock::TruncatedNotice { .. } => {
                let notice = render_tool_output_text(std::slice::from_ref(block));
                parts.push(WireBlock::Text {
                    text: Cow::Owned(notice),
                    cache_control: None,
                });
            }
            _ => {}
        }
    }
    WireToolResultContent::Parts(parts)
}

fn convert_wire_message(
    msg: &medal_protocol::Message,
    allow_unsigned_thinking: bool,
) -> (&'static str, Vec<WireBlock<'_>>) {
    let wire_role = match msg.role {
        Role::Assistant => "assistant",
        Role::System | Role::User | Role::Tool => "user",
    };

    let mut blocks = Vec::with_capacity(msg.content.len());
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                blocks.push(WireBlock::Text {
                    text: Cow::Borrowed(text.as_str()),
                    cache_control: None,
                });
            }
            ContentBlock::Image {
                media_type, source, ..
            } => {
                if let Some(img) = encode_wire_image(media_type, source) {
                    blocks.push(img);
                }
            }
            ContentBlock::Document {
                media_type,
                source,
                title,
                extracted_text,
            } => {
                if let Some(doc) = encode_wire_document(
                    media_type,
                    source,
                    title.as_deref(),
                    extracted_text.as_deref(),
                ) {
                    blocks.push(doc);
                }
            }
            ContentBlock::Thinking {
                text,
                signature,
                redacted,
            } => {
                if *redacted {
                    blocks.push(WireBlock::RedactedThinking {
                        data: signature.as_deref().unwrap_or(""),
                        cache_control: None,
                    });
                } else if let Some(sig) = signature {
                    blocks.push(WireBlock::Thinking {
                        thinking: text.as_str(),
                        signature: Some(sig.as_str()),
                        cache_control: None,
                    });
                } else if allow_unsigned_thinking && !text.is_empty() {
                    blocks.push(WireBlock::Thinking {
                        thinking: text.as_str(),
                        signature: None,
                        cache_control: None,
                    });
                }
            }
            ContentBlock::ToolUse { id, name, input } => {
                blocks.push(WireBlock::ToolUse {
                    id: id.as_str(),
                    name: name.as_str(),
                    input: NormalizedToolInput::new(input),
                    cache_control: None,
                });
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                blocks.push(WireBlock::ToolResult {
                    tool_use_id: tool_use_id.as_str(),
                    content: encode_wire_tool_result_content(content),
                    is_error: *is_error,
                    cache_control: None,
                });
            }
            _ => {}
        }
    }

    (wire_role, blocks)
}

fn build_wire_messages<'a>(
    request: &'a ModelRequest,
    config: &AnthropicConfig,
    cache_ctrl: WireCacheControl,
) -> Vec<WireBorrowedMessage<'a>> {
    let mut wire_msgs: Vec<WireBorrowedMessage<'a>> = Vec::with_capacity(request.messages.len());

    for msg in &request.messages {
        let (wire_role, blocks) = convert_wire_message(msg, config.allow_unsigned_thinking);
        if blocks.is_empty() {
            continue;
        }
        if wire_msgs.last().is_some_and(|prev| prev.role == wire_role) {
            let breaks_thinking_order = wire_role == "assistant"
                && wire_msgs
                    .last()
                    .is_some_and(|prev| prev.content.iter().any(|b| !b.is_thinking()))
                && blocks.iter().any(WireBlock::is_thinking);
            if breaks_thinking_order {
                wire_msgs.push(WireBorrowedMessage {
                    role: "user",
                    content: vec![WireBlock::Text {
                        text: Cow::Borrowed("Continue."),
                        cache_control: None,
                    }],
                });
                wire_msgs.push(WireBorrowedMessage {
                    role: wire_role,
                    content: blocks,
                });
            } else if let Some(prev) = wire_msgs.last_mut() {
                prev.content.extend(blocks);
            }
        } else {
            wire_msgs.push(WireBorrowedMessage {
                role: wire_role,
                content: blocks,
            });
        }
    }

    if request.enable_prompt_cache {
        place_wire_user_cache_breakpoint(&mut wire_msgs, cache_ctrl);
    }
    wire_msgs
}

/// 零 DOM 流式序列化 Anthropic Messages API JSON 请求字节（与 [`build_request_body`] 语义完全等价）。
pub(crate) fn encode_request_body(
    request: &ModelRequest,
    config: &AnthropicConfig,
) -> Result<Vec<u8>, serde_json::Error> {
    let allow_extended_ttl = allows_extended_cache_ttl(config);
    let cache_ctrl = wire_cache_control(request.cache_ttl, allow_extended_ttl);
    let wire_msgs = build_wire_messages(request, config, cache_ctrl);

    let system = if request.system_prompt.is_empty() {
        None
    } else if request.enable_prompt_cache {
        Some(WireSystem::Cached([WireSystemTextBlock {
            kind: "text",
            text: request.system_prompt.as_str(),
            cache_control: cache_ctrl,
        }]))
    } else {
        Some(WireSystem::Plain(request.system_prompt.as_str()))
    };

    let tools = if request.tools.is_empty() {
        None
    } else {
        let last_idx = request.tools.len() - 1;
        Some(
            request
                .tools
                .iter()
                .enumerate()
                .map(|(idx, spec)| WireTool {
                    name: spec.name.as_str(),
                    description: spec.description.as_str(),
                    input_schema: &spec.input_schema,
                    cache_control: (request.enable_prompt_cache && idx == last_idx)
                        .then_some(cache_ctrl),
                })
                .collect(),
        )
    };

    let is_legacy = is_legacy_2023_api_version(&config.api_version);
    let thinking = match request.thinking.mode {
        ThinkingMode::Adaptive { display } if !is_legacy => Some(WireThinking::Adaptive {
            display: display.as_str(),
        }),
        ThinkingMode::Budget { budget_tokens } if request.max_tokens > 1_024 => {
            let max_budget = request.max_tokens - 1;
            Some(WireThinking::Enabled {
                budget_tokens: budget_tokens.clamp(1_024, max_budget),
            })
        }
        ThinkingMode::Adaptive { .. } | ThinkingMode::Budget { .. } | ThinkingMode::Disabled => {
            None
        }
    };

    let output_config = (!is_legacy)
        .then_some(request.thinking.effort)
        .flatten()
        .map(|effort| WireOutputConfig {
            effort: normalize_anthropic_effort(effort),
        });

    let temperature = if !config.omit_temperature && thinking.is_none() {
        request.temperature
    } else {
        None
    };

    let wire_req = WireAnthropicRequest {
        model: request.model.as_str(),
        max_tokens: request.max_tokens,
        stream: true,
        messages: wire_msgs,
        system,
        tools,
        thinking,
        output_config,
        temperature,
    };

    serialize_json_with_capacity(estimate_request_json_capacity(request), &wire_req)
}

#[cfg(test)]
mod tests {
    use medal_core::{CacheTtl, ModelRequest, ReasoningEffort, ThinkingConfig};
    use medal_protocol::{
        CapabilityKind, ConcurrencySafety, ContentBlock, MediaSource, Message, Role, ToolCallId,
        ToolOutputBlock, ToolSpec,
    };
    use serde_json::{Value, json};

    use super::{build_request_body, encode_request_body};
    use crate::anthropic::AnthropicConfig;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn encode_request_body_matches_build_request_body_across_variants() {
        let cid1 = ToolCallId::new("call_1").unwrap();
        let cid2 = ToolCallId::new("call_2").unwrap();
        let tools = vec![
            ToolSpec {
                name: "read_file".to_owned(),
                description: "Read a file".to_owned(),
                input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                capability: CapabilityKind::FsRead,
                concurrency: ConcurrencySafety::ReadOnlyParallel,
            },
            ToolSpec {
                name: "grep".to_owned(),
                description: "Search files".to_owned(),
                input_schema: json!({"type": "object"}),
                capability: CapabilityKind::FsRead,
                concurrency: ConcurrencySafety::ReadOnlyParallel,
            },
        ];
        let messages = vec![
            Message::new(
                Role::User,
                vec![
                    ContentBlock::text("Hello"),
                    ContentBlock::Image {
                        media_type: "image/png".to_owned(),
                        source: MediaSource::Base64 {
                            data: "AQID".to_owned(),
                        },
                        detail: Some("high".to_owned()),
                    },
                    ContentBlock::Image {
                        media_type: "image/jpeg".to_owned(),
                        source: MediaSource::Url {
                            url: "https://example.com/a.jpg".to_owned(),
                        },
                        detail: None,
                    },
                    ContentBlock::Document {
                        media_type: "application/pdf".to_owned(),
                        source: MediaSource::Base64 {
                            data: "JVBERi0=".to_owned(),
                        },
                        title: Some("spec.pdf".to_owned()),
                        extracted_text: Some("fallback".to_owned()),
                    },
                    ContentBlock::Document {
                        media_type: "text/plain".to_owned(),
                        source: MediaSource::Base64 {
                            data: "abc".to_owned(),
                        },
                        title: None,
                        extracted_text: Some("plain doc".to_owned()),
                    },
                ],
            ),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "plan".to_owned(),
                    signature: Some("sig_1".to_owned()),
                    redacted: false,
                },
                ContentBlock::text("Calling tools"),
                ContentBlock::ToolUse {
                    id: cid1.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "Cargo.toml"}),
                },
                ContentBlock::ToolUse {
                    id: cid2.clone(),
                    name: "grep".to_owned(),
                    input: json!("not-an-object"),
                },
            ]),
            // Consecutive assistant with thinking after non-thinking triggers "Continue."
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: String::new(),
                    signature: Some("redacted_payload".to_owned()),
                    redacted: true,
                },
                ContentBlock::Thinking {
                    text: "unsigned thought".to_owned(),
                    signature: None,
                    redacted: false,
                },
                ContentBlock::text("More assistant output"),
            ]),
            Message::tool_results(vec![
                ContentBlock::tool_result_text(cid1, "Cargo contents", false),
                ContentBlock::ToolResult {
                    tool_use_id: cid2,
                    content: vec![
                        ToolOutputBlock::text("header"),
                        ToolOutputBlock::image_base64("image/png", "AAEC", Some("img".to_owned())),
                        ToolOutputBlock::Resource {
                            uri: "file:///a.pdf".to_owned(),
                            media_type: "application/pdf".to_owned(),
                            title: Some("a.pdf".to_owned()),
                            text: Some("text fallback".to_owned()),
                            source: Some(MediaSource::Base64 {
                                data: "JVBERi0=".to_owned(),
                            }),
                        },
                        ToolOutputBlock::Resource {
                            uri: "file:///note.txt".to_owned(),
                            media_type: "text/plain".to_owned(),
                            title: None,
                            text: Some("note body".to_owned()),
                            source: None,
                        },
                        ToolOutputBlock::TruncatedNotice {
                            original_bytes: 1000,
                            kept_bytes: 200,
                            spill_path: Some("/tmp/spill.txt".to_owned()),
                        },
                    ],
                    is_error: true,
                },
            ]),
            // Consecutive user with <system_reminder> tests merging + breakpoint placement
            Message::user_text("  <system_reminder>ephemeral</system_reminder>"),
        ];

        // 1. Modern 2026-10-21 + adaptive + extended cache
        let req_modern = ModelRequest {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: "System prompt".to_owned(),
            messages: messages.clone(),
            tools: tools.clone(),
            max_tokens: 8_192,
            temperature: Some(0.5),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: Some("k".to_owned()),
        };
        let cfg_modern = AnthropicConfig::new("sk-test");
        let expected = build_request_body(&req_modern, &cfg_modern);
        let encoded = encode_request_body(&req_modern, &cfg_modern).unwrap();
        let actual: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(actual, expected);

        // 2. Legacy 2023 + disabled thinking + temperature + unsigned thinking + no cache
        let req_legacy = ModelRequest {
            model: "deepseek-chat".to_owned(),
            system_prompt: "System".to_owned(),
            messages,
            tools,
            max_tokens: 4_096,
            temperature: Some(0.5),
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let cfg_legacy = AnthropicConfig::deepseek_anthropic("sk-ds");
        let expected = build_request_body(&req_legacy, &cfg_legacy);
        let encoded = encode_request_body(&req_legacy, &cfg_legacy).unwrap();
        let actual: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(actual, expected);

        // 3. Budget thinking
        let mut req_budget = req_legacy;
        req_budget.thinking = ThinkingConfig::budget(2_048);
        let expected = build_request_body(&req_budget, &cfg_legacy);
        let encoded = encode_request_body(&req_budget, &cfg_legacy).unwrap();
        let actual: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(actual, expected);
    }
}
