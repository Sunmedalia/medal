use medal_core::{
    CacheTtl, ModelRequest, ReasoningEffort, ThinkingConfig, ThinkingDisplay, ThinkingMode,
};
use medal_protocol::{ContentBlock, Message, Role};
use serde_json::{Value, json};

use super::OpenAiResponsesConfig;
use crate::http::{
    is_openai_official_base_url, join_text_blocks, normalize_tool_use_input,
    render_tool_output_with_status, resolve_media_to_data_url,
};

/// 将标准 [`ModelRequest`] 转换为 OpenAI Responses API JSON 请求体。
pub(crate) fn build_request_body(request: &ModelRequest, config: &OpenAiResponsesConfig) -> Value {
    let mut root = serde_json::Map::new();
    root.insert("model".to_owned(), json!(request.model));
    root.insert("stream".to_owned(), json!(true));
    root.insert("store".to_owned(), json!(config.store));
    root.insert("max_output_tokens".to_owned(), json!(request.max_tokens));

    if !request.system_prompt.is_empty() {
        root.insert("instructions".to_owned(), json!(request.system_prompt));
    }

    root.insert(
        "input".to_owned(),
        Value::Array(build_input_items(&request.messages)),
    );

    if !request.tools.is_empty() {
        let tools_json: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "type": "function",
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": spec.input_schema
                })
            })
            .collect();
        root.insert("tools".to_owned(), Value::Array(tools_json));
    }

    if let Some(reasoning_val) = build_reasoning_object(&request.thinking, &request.model) {
        root.insert("reasoning".to_owned(), reasoning_val);
    }

    if !config.store && config.include_encrypted_reasoning {
        root.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
    }

    if request.enable_prompt_cache {
        if let Some(key) = &request.cache_key {
            root.insert("prompt_cache_key".to_owned(), json!(key));
        }
        let send_retention = config
            .send_extended_cache_retention
            .unwrap_or_else(|| is_openai_official_base_url(&config.base_url));
        if send_retention
            && request.cache_ttl == CacheTtl::Extended
            && !config.extended_cache_retention.is_empty()
        {
            root.insert(
                "prompt_cache_retention".to_owned(),
                json!(config.extended_cache_retention),
            );
        }
    }

    if let Some(tier) = &config.service_tier {
        root.insert("service_tier".to_owned(), json!(tier));
    }

    if !config.omit_temperature
        && !request.thinking.is_enabled()
        && let Some(temp) = request.temperature
    {
        root.insert("temperature".to_owned(), json!(temp));
    }

    Value::Object(root)
}

fn append_responses_user_item(blocks: &[ContentBlock], items: &mut Vec<Value>) {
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
                    parts.push(json!({ "type": "input_text", "text": text }));
                }
                ContentBlock::Image {
                    media_type,
                    source,
                    detail,
                } => {
                    if let Some(url) = resolve_media_to_data_url(media_type, source) {
                        let mut obj = serde_json::Map::new();
                        obj.insert("type".to_owned(), json!("input_image"));
                        obj.insert("image_url".to_owned(), json!(url));
                        if let Some(d) = detail {
                            obj.insert("detail".to_owned(), json!(d));
                        }
                        parts.push(Value::Object(obj));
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
                            "type": "input_file",
                            "filename": title.as_deref().unwrap_or("document.pdf"),
                            "file_data": data_url
                        }));
                    } else if let Some(text) = extracted_text {
                        let label = title.as_deref().unwrap_or(media_type.as_str());
                        parts.push(json!({
                            "type": "input_text",
                            "text": format!("[Document: {label}]\n{text}")
                        }));
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            items.push(json!({ "role": "user", "content": parts }));
        }
    } else {
        let text = join_text_blocks(blocks);
        if !text.is_empty() {
            items.push(json!({ "role": "user", "content": text }));
        }
    }
}

fn build_input_items(messages: &[Message]) -> Vec<Value> {
    let mut items = Vec::new();
    for msg in messages {
        match msg.role {
            Role::System => {
                let text = join_text_blocks(&msg.content);
                if !text.is_empty() {
                    items.push(json!({ "role": "developer", "content": text }));
                }
            }
            Role::User => append_responses_user_item(&msg.content, &mut items),
            Role::Assistant => append_assistant_items(msg, &mut items),
            Role::Tool => append_responses_tool_items(&msg.content, &mut items),
        }
    }
    items
}

fn append_responses_tool_items(blocks: &[ContentBlock], items: &mut Vec<Value>) {
    for block in blocks {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        {
            let has_media = content
                .iter()
                .any(|b| matches!(b, medal_protocol::ToolOutputBlock::Image { .. }));
            if has_media {
                let mut parts = Vec::new();
                let text = render_tool_output_with_status(content, *is_error);
                if !text.is_empty() {
                    parts.push(json!({ "type": "input_text", "text": text }));
                }
                for item in content {
                    if let medal_protocol::ToolOutputBlock::Image {
                        media_type, source, ..
                    } = item
                        && let Some(url) = resolve_media_to_data_url(media_type, source)
                    {
                        parts.push(json!({
                            "type": "input_image",
                            "image_url": url
                        }));
                    }
                }
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_use_id.as_str(),
                    "output": parts
                }));
            } else {
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_use_id.as_str(),
                    "output": render_tool_output_with_status(content, *is_error)
                }));
            }
        }
    }
}

fn append_assistant_items(msg: &Message, items: &mut Vec<Value>) {
    for block in &msg.content {
        match block {
            ContentBlock::Thinking {
                text,
                signature: Some(enc),
                ..
            } => {
                let summary = if text.is_empty() {
                    Vec::new()
                } else {
                    vec![json!({ "type": "summary_text", "text": text })]
                };
                items.push(json!({
                    "type": "reasoning",
                    "summary": summary,
                    "encrypted_content": enc
                }));
            }
            ContentBlock::Text { text } if !text.is_empty() => {
                items.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": text }]
                }));
            }
            ContentBlock::ToolUse { id, name, input } => {
                items.push(json!({
                    "type": "function_call",
                    "call_id": id.as_str(),
                    "name": name,
                    "arguments": normalize_tool_use_input(input).to_string()
                }));
            }
            _ => {}
        }
    }
}

fn supports_responses_xhigh(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let bare = lower.strip_prefix("openai/").unwrap_or(&lower);
    bare.starts_with("gpt-6")
        || bare.starts_with("gpt-5.2")
        || bare.starts_with("gpt-5.3")
        || bare.starts_with("gpt-5.4")
        || bare.contains("codex-max")
}

fn normalize_responses_effort(effort: ReasoningEffort, model: &str) -> &'static str {
    match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        // OpenAI Responses API 未定义 "max"，统一规范化为 "high" 避免 HTTP 400。
        ReasoningEffort::High | ReasoningEffort::Max => "high",
        ReasoningEffort::XHigh => {
            if supports_responses_xhigh(model) {
                "xhigh"
            } else {
                "high"
            }
        }
    }
}

fn build_reasoning_object(thinking: &ThinkingConfig, model: &str) -> Option<Value> {
    let mut obj = serde_json::Map::new();
    if let Some(effort) = thinking.effort {
        obj.insert(
            "effort".to_owned(),
            json!(normalize_responses_effort(effort, model)),
        );
    }
    if let ThinkingMode::Adaptive {
        display: ThinkingDisplay::Summarized,
    } = thinking.mode
    {
        obj.insert("summary".to_owned(), json!("auto"));
    }
    if obj.is_empty() {
        None
    } else {
        Some(Value::Object(obj))
    }
}
