use medal_core::ModelRequest;
use medal_protocol::{ContentBlock, Message, Role};
use serde_json::{Value, json};

use crate::http::{normalize_tool_use_input, render_tool_output_text, resolve_media_to_base64};

/// 将标准 [`ModelRequest`] 转换为 AWS Bedrock Converse Stream JSON 请求体。
pub(crate) fn build_converse_request_body(request: &ModelRequest) -> Value {
    let mut root = serde_json::Map::new();

    if !request.system_prompt.is_empty() {
        root.insert(
            "system".to_owned(),
            json!([{ "text": request.system_prompt }]),
        );
    }

    let messages = encode_bedrock_messages(&request.messages);
    root.insert("messages".to_owned(), Value::Array(messages));

    let mut inference = serde_json::Map::new();
    inference.insert("maxTokens".to_owned(), json!(request.max_tokens));
    if let Some(temp) = request.temperature {
        inference.insert("temperature".to_owned(), json!(temp));
    }
    root.insert("inferenceConfig".to_owned(), Value::Object(inference));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "toolSpec": {
                        "name": spec.name,
                        "description": spec.description,
                        "inputSchema": { "json": spec.input_schema }
                    }
                })
            })
            .collect();
        root.insert("toolConfig".to_owned(), json!({ "tools": tools }));
    }

    Value::Object(root)
}

fn bedrock_image_format(media_type: &str) -> &'static str {
    match media_type {
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

fn encode_bedrock_image_block(
    media_type: &str,
    source: &medal_protocol::MediaSource,
) -> Option<Value> {
    resolve_media_to_base64(source).map(|data| {
        json!({
            "image": {
                "format": bedrock_image_format(media_type),
                "source": { "bytes": data }
            }
        })
    })
}

fn encode_bedrock_messages(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for msg in messages {
        let role = match msg.role {
            Role::Assistant => "assistant",
            Role::System | Role::User | Role::Tool => "user",
        };
        let mut blocks = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    blocks.push(json!({ "text": text }));
                }
                ContentBlock::Image {
                    media_type, source, ..
                } => {
                    if let Some(img) = encode_bedrock_image_block(media_type, source) {
                        blocks.push(img);
                    }
                }
                ContentBlock::Document {
                    media_type,
                    source,
                    title,
                    extracted_text,
                } => {
                    if media_type.eq_ignore_ascii_case("application/pdf")
                        && let Some(data) = resolve_media_to_base64(source)
                    {
                        blocks.push(json!({
                            "document": {
                                "format": "pdf",
                                "name": sanitize_bedrock_doc_name(title.as_deref().unwrap_or("document")),
                                "source": { "bytes": data }
                            }
                        }));
                    } else if let Some(text) = extracted_text {
                        blocks.push(json!({ "text": text }));
                    }
                }
                ContentBlock::ToolUse { id, name, input } => {
                    let wire_input = normalize_tool_use_input(input);
                    blocks.push(json!({
                        "toolUse": {
                            "toolUseId": id.as_str(),
                            "name": name,
                            "input": wire_input.as_ref()
                        }
                    }));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let mut tr_blocks = vec![json!({ "text": render_tool_output_text(content) })];
                    for item in content {
                        if let medal_protocol::ToolOutputBlock::Image {
                            media_type, source, ..
                        } = item
                            && let Some(img) = encode_bedrock_image_block(media_type, source)
                        {
                            tr_blocks.push(img);
                        }
                    }
                    blocks.push(json!({
                        "toolResult": {
                            "toolUseId": tool_use_id.as_str(),
                            "content": tr_blocks,
                            "status": if *is_error { "error" } else { "success" }
                        }
                    }));
                }
                _ => {}
            }
        }
        if blocks.is_empty() {
            continue;
        }
        if let Some(prev) = out.last_mut()
            && prev["role"].as_str() == Some(role)
            && let Some(arr) = prev["content"].as_array_mut()
        {
            arr.extend(blocks);
        } else {
            out.push(json!({ "role": role, "content": blocks }));
        }
    }
    out
}

fn sanitize_bedrock_doc_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | ' ' | '(' | ')' | '[' | ']') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "document".to_owned()
    } else {
        trimmed.to_owned()
    }
}
