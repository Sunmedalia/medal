use medal_core::{ModelRequest, ReasoningEffort};
use medal_protocol::{ContentBlock, Message, Role};
use serde_json::{Value, json};

use super::{
    ChatReasoningStyle, MaxTokensField, OpenAiConfig, ReasoningHistoryPolicy, TemperaturePolicy,
};
use crate::http::{
    join_text_blocks, join_thinking_blocks, normalize_tool_use_input,
    render_tool_output_with_status, resolve_media_to_data_url,
};

/// 将标准 [`ModelRequest`] 转换为 OpenAI Chat Completions JSON 请求体。
pub(crate) fn build_request_body(request: &ModelRequest, config: &OpenAiConfig) -> Value {
    let mut wire_messages = Vec::new();
    if !request.system_prompt.is_empty() {
        wire_messages.push(json!({
            "role": config.system_role.as_str(),
            "content": request.system_prompt
        }));
    }

    for msg in &request.messages {
        append_wire_message(msg, config, &mut wire_messages);
    }

    let mut root = serde_json::Map::new();
    root.insert("model".to_owned(), json!(request.model));
    root.insert("messages".to_owned(), Value::Array(wire_messages));
    root.insert("stream".to_owned(), json!(true));

    let max_field = match config.max_tokens_field {
        MaxTokensField::MaxTokens => "max_tokens",
        MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
    };
    root.insert(max_field.to_owned(), json!(request.max_tokens));

    if config.include_stream_usage {
        root.insert(
            "stream_options".to_owned(),
            json!({ "include_usage": true }),
        );
    }

    match config.reasoning_style {
        ChatReasoningStyle::ReasoningEffort => {
            if let Some(effort) = request.thinking.effort {
                root.insert(
                    "reasoning_effort".to_owned(),
                    json!(normalize_openai_chat_effort(effort)),
                );
            }
        }
        ChatReasoningStyle::DeepSeekThinking => {
            let mode_str = if request.thinking.is_enabled() {
                "enabled"
            } else {
                "disabled"
            };
            root.insert("thinking".to_owned(), json!({ "type": mode_str }));
        }
        ChatReasoningStyle::None => {}
    }

    let allow_temp = match config.temperature_policy {
        TemperaturePolicy::AlwaysSend => true,
        TemperaturePolicy::OmitWhenReasoning => {
            !request.thinking.is_enabled()
                && config.max_tokens_field != MaxTokensField::MaxCompletionTokens
        }
        TemperaturePolicy::AlwaysOmit => false,
    };
    if allow_temp && let Some(temp) = request.temperature {
        root.insert("temperature".to_owned(), json!(temp));
    }

    if config.send_prompt_cache_key
        && request.enable_prompt_cache
        && let Some(key) = &request.cache_key
    {
        root.insert("prompt_cache_key".to_owned(), json!(key));
    }

    if !request.tools.is_empty() {
        let tools_json: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "type": "function",
                    "function": {
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.input_schema
                    }
                })
            })
            .collect();
        root.insert("tools".to_owned(), Value::Array(tools_json));
    }

    Value::Object(root)
}

fn append_openai_user_message(blocks: &[ContentBlock], wire_messages: &mut Vec<Value>) {
    let has_media = blocks.iter().any(|b| {
        matches!(
            b,
            ContentBlock::Image { .. } | ContentBlock::Document { .. }
        )
    });
    if has_media {
        let mut parts = Vec::new();
        for block in blocks {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    parts.push(json!({ "type": "text", "text": text }));
                }
                ContentBlock::Image {
                    media_type,
                    source,
                    detail,
                } => {
                    if let Some(url) = resolve_media_to_data_url(media_type, source) {
                        let mut img = serde_json::Map::new();
                        img.insert("url".to_owned(), json!(url));
                        if let Some(d) = detail {
                            img.insert("detail".to_owned(), json!(d));
                        }
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": Value::Object(img)
                        }));
                    }
                }
                ContentBlock::Document {
                    media_type,
                    source,
                    title,
                    extracted_text,
                } => {
                    if media_type.eq_ignore_ascii_case("application/pdf")
                        && let Some(data_url) = resolve_media_to_data_url(media_type, source)
                    {
                        parts.push(json!({
                            "type": "file",
                            "file": {
                                "filename": title.as_deref().unwrap_or("document.pdf"),
                                "file_data": data_url
                            }
                        }));
                    } else if let Some(text) = extracted_text {
                        let label = title.as_deref().unwrap_or(media_type.as_str());
                        parts.push(json!({
                            "type": "text",
                            "text": format!("[Document: {label}]\n{text}")
                        }));
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            wire_messages.push(json!({ "role": "user", "content": parts }));
        }
    } else {
        let text = join_text_blocks(blocks);
        if !text.is_empty() {
            wire_messages.push(json!({ "role": "user", "content": text }));
        }
    }
}

fn append_wire_message(msg: &Message, config: &OpenAiConfig, wire_messages: &mut Vec<Value>) {
    match msg.role {
        Role::System => {
            let text = join_text_blocks(&msg.content);
            if !text.is_empty() {
                wire_messages.push(json!({
                    "role": config.system_role.as_str(),
                    "content": text
                }));
            }
        }
        Role::User => append_openai_user_message(&msg.content, wire_messages),
        Role::Assistant => {
            let text = join_text_blocks(&msg.content);
            let tool_calls: Vec<Value> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, name, input } => Some(json!({
                        "id": id.as_str(),
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": normalize_tool_use_input(input).to_string()
                        }
                    })),
                    _ => None,
                })
                .collect();

            let mut obj = serde_json::Map::new();
            obj.insert("role".to_owned(), json!("assistant"));

            if config.reasoning_history == ReasoningHistoryPolicy::PreserveReasoningContent {
                let reasoning = join_thinking_blocks(&msg.content);
                if !reasoning.is_empty() {
                    obj.insert("reasoning_content".to_owned(), json!(reasoning));
                }
            }

            if tool_calls.is_empty() {
                obj.insert("content".to_owned(), json!(text));
            } else {
                let content_val = if text.is_empty() {
                    Value::Null
                } else {
                    json!(text)
                };
                obj.insert("content".to_owned(), content_val);
                obj.insert("tool_calls".to_owned(), Value::Array(tool_calls));
            }
            wire_messages.push(Value::Object(obj));
        }
        Role::Tool => {
            // OpenAI 协议要求每条 tool_result 作为一条独立 `"role": "tool"` 消息发送，
            // 且无原生 is_error 字段，故在 is_error=true 时显式附加 [ERROR] 前缀；
            // 若工具结果包含图片附件，随后追加一条含 image_url 的用户视觉补丁消息。
            let mut deferred_media_parts = Vec::new();
            for block in &msg.content {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = block
                {
                    wire_messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tool_use_id.as_str(),
                        "content": render_tool_output_with_status(content, *is_error)
                    }));
                    for item in content {
                        if let medal_protocol::ToolOutputBlock::Image {
                            media_type, source, ..
                        } = item
                            && let Some(url) = resolve_media_to_data_url(media_type, source)
                        {
                            deferred_media_parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": url }
                            }));
                        }
                    }
                }
            }
            if !deferred_media_parts.is_empty() {
                deferred_media_parts.insert(
                    0,
                    json!({ "type": "text", "text": "Attached image(s) returned by tool output:" }),
                );
                wire_messages.push(json!({ "role": "user", "content": deferred_media_parts }));
            }
        }
    }
}

fn normalize_openai_chat_effort(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        // OpenAI Chat Completions 仅接受 low / medium / high，不支持 xhigh / max
        ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max => "high",
    }
}
