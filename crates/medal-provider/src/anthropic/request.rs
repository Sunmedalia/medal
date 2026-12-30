use medal_core::{CacheTtl, ModelRequest, ThinkingMode};
use medal_protocol::{ContentBlock, Role};
use serde_json::{Value, json};

use super::AnthropicConfig;
use super::compat::{
    allows_extended_cache_ttl, is_legacy_2023_api_version, normalize_anthropic_effort,
};
use crate::http::{normalize_tool_use_input, render_tool_output_text, resolve_media_to_base64};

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
