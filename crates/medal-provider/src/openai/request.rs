use std::borrow::Cow;

use medal_core::{ModelRequest, ReasoningEffort};
use medal_protocol::{ContentBlock, Message, Role};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    ChatReasoningStyle, MaxTokensField, OpenAiConfig, ReasoningHistoryPolicy, TemperaturePolicy,
};
use crate::http::{
    NormalizedToolInput, estimate_request_json_capacity, join_text_blocks, join_text_blocks_cow,
    join_thinking_blocks, join_thinking_blocks_cow, normalize_tool_use_input,
    render_tool_output_with_status, render_tool_output_with_status_cow, resolve_media_to_data_url,
    resolve_media_to_data_url_cow, serialize_json_with_capacity,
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

#[derive(Serialize)]
struct WireStreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct WireDeepSeekThinking {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct WireOpenAiTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireOpenAiFunctionSpec<'a>,
}

#[derive(Serialize)]
struct WireOpenAiFunctionSpec<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

#[derive(Serialize)]
struct WireImageUrl<'a> {
    url: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
}

#[derive(Serialize)]
struct WireOpenAiFile<'a> {
    filename: &'a str,
    file_data: Cow<'a, str>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum WireOpenAiPart<'a> {
    #[serde(rename = "text")]
    Text { text: Cow<'a, str> },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: WireImageUrl<'a> },
    #[serde(rename = "file")]
    File { file: WireOpenAiFile<'a> },
}

#[derive(Serialize)]
struct WireOpenAiToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireOpenAiToolCallFunction<'a>,
}

#[derive(Serialize)]
struct WireOpenAiToolCallFunction<'a> {
    name: &'a str,
    arguments: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireOpenAiMessage<'a> {
    Text {
        role: &'static str,
        content: Cow<'a, str>,
    },
    Parts {
        role: &'static str,
        content: Vec<WireOpenAiPart<'a>>,
    },
    Assistant {
        role: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<Cow<'a, str>>,
        content: Option<Cow<'a, str>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_calls: Option<Vec<WireOpenAiToolCall<'a>>>,
    },
    Tool {
        role: &'static str,
        tool_call_id: &'a str,
        content: Cow<'a, str>,
    },
}

#[derive(Serialize)]
struct WireOpenAiRequest<'a> {
    model: &'a str,
    messages: Vec<WireOpenAiMessage<'a>>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<WireStreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<WireDeepSeekThinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<WireOpenAiTool<'a>>>,
}

fn append_wire_user_message<'a>(
    blocks: &'a [ContentBlock],
    wire_messages: &mut Vec<WireOpenAiMessage<'a>>,
) {
    let has_media = blocks.iter().any(|b| {
        matches!(
            b,
            ContentBlock::Image { .. } | ContentBlock::Document { .. }
        )
    });
    if has_media {
        let mut parts = Vec::with_capacity(blocks.len());
        for block in blocks {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    parts.push(WireOpenAiPart::Text {
                        text: Cow::Borrowed(text.as_str()),
                    });
                }
                ContentBlock::Image {
                    media_type,
                    source,
                    detail,
                } => {
                    if let Some(url) = resolve_media_to_data_url_cow(media_type, source) {
                        parts.push(WireOpenAiPart::ImageUrl {
                            image_url: WireImageUrl {
                                url,
                                detail: detail.as_deref(),
                            },
                        });
                    }
                }
                ContentBlock::Document {
                    media_type,
                    source,
                    title,
                    extracted_text,
                } => {
                    if media_type.eq_ignore_ascii_case("application/pdf")
                        && let Some(data_url) = resolve_media_to_data_url_cow(media_type, source)
                    {
                        parts.push(WireOpenAiPart::File {
                            file: WireOpenAiFile {
                                filename: title.as_deref().unwrap_or("document.pdf"),
                                file_data: data_url,
                            },
                        });
                    } else if let Some(text) = extracted_text {
                        let label = title.as_deref().unwrap_or(media_type.as_str());
                        parts.push(WireOpenAiPart::Text {
                            text: Cow::Owned(format!("[Document: {label}]\n{text}")),
                        });
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            wire_messages.push(WireOpenAiMessage::Parts {
                role: "user",
                content: parts,
            });
        }
    } else {
        let text = join_text_blocks_cow(blocks);
        if !text.is_empty() {
            wire_messages.push(WireOpenAiMessage::Text {
                role: "user",
                content: text,
            });
        }
    }
}

fn append_wire_borrowed_message<'a>(
    msg: &'a Message,
    config: &OpenAiConfig,
    wire_messages: &mut Vec<WireOpenAiMessage<'a>>,
) -> Result<(), serde_json::Error> {
    match msg.role {
        Role::System => {
            let text = join_text_blocks_cow(&msg.content);
            if !text.is_empty() {
                wire_messages.push(WireOpenAiMessage::Text {
                    role: config.system_role.as_str(),
                    content: text,
                });
            }
        }
        Role::User => append_wire_user_message(&msg.content, wire_messages),
        Role::Assistant => {
            let text = join_text_blocks_cow(&msg.content);
            let mut tool_calls = Vec::new();
            for block in &msg.content {
                if let ContentBlock::ToolUse { id, name, input } = block {
                    let arguments = serde_json::to_string(&NormalizedToolInput::new(input))?;
                    tool_calls.push(WireOpenAiToolCall {
                        id: id.as_str(),
                        kind: "function",
                        function: WireOpenAiToolCallFunction {
                            name: name.as_str(),
                            arguments,
                        },
                    });
                }
            }

            let reasoning_content =
                if config.reasoning_history == ReasoningHistoryPolicy::PreserveReasoningContent {
                    let reasoning = join_thinking_blocks_cow(&msg.content);
                    (!reasoning.is_empty()).then_some(reasoning)
                } else {
                    None
                };

            let (content, tool_calls) = if tool_calls.is_empty() {
                (Some(text), None)
            } else {
                let content = (!text.is_empty()).then_some(text);
                (content, Some(tool_calls))
            };

            wire_messages.push(WireOpenAiMessage::Assistant {
                role: "assistant",
                reasoning_content,
                content,
                tool_calls,
            });
        }
        Role::Tool => {
            let mut deferred_media_parts = Vec::new();
            for block in &msg.content {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = block
                {
                    wire_messages.push(WireOpenAiMessage::Tool {
                        role: "tool",
                        tool_call_id: tool_use_id.as_str(),
                        content: render_tool_output_with_status_cow(content, *is_error),
                    });
                    for item in content {
                        if let medal_protocol::ToolOutputBlock::Image {
                            media_type, source, ..
                        } = item
                            && let Some(url) = resolve_media_to_data_url_cow(media_type, source)
                        {
                            deferred_media_parts.push(WireOpenAiPart::ImageUrl {
                                image_url: WireImageUrl { url, detail: None },
                            });
                        }
                    }
                }
            }
            if !deferred_media_parts.is_empty() {
                deferred_media_parts.insert(
                    0,
                    WireOpenAiPart::Text {
                        text: Cow::Borrowed("Attached image(s) returned by tool output:"),
                    },
                );
                wire_messages.push(WireOpenAiMessage::Parts {
                    role: "user",
                    content: deferred_media_parts,
                });
            }
        }
    }
    Ok(())
}

/// 零 DOM 流式序列化 OpenAI Chat Completions JSON 请求字节（与 [`build_request_body`] 语义完全等价）。
pub(crate) fn encode_request_body(
    request: &ModelRequest,
    config: &OpenAiConfig,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut wire_messages = Vec::with_capacity(request.messages.len().saturating_add(1));
    if !request.system_prompt.is_empty() {
        wire_messages.push(WireOpenAiMessage::Text {
            role: config.system_role.as_str(),
            content: Cow::Borrowed(request.system_prompt.as_str()),
        });
    }

    for msg in &request.messages {
        append_wire_borrowed_message(msg, config, &mut wire_messages)?;
    }

    let (max_tokens, max_completion_tokens) = match config.max_tokens_field {
        MaxTokensField::MaxTokens => (Some(request.max_tokens), None),
        MaxTokensField::MaxCompletionTokens => (None, Some(request.max_tokens)),
    };

    let stream_options = config.include_stream_usage.then_some(WireStreamOptions {
        include_usage: true,
    });

    let (reasoning_effort, thinking) = match config.reasoning_style {
        ChatReasoningStyle::ReasoningEffort => (
            request.thinking.effort.map(normalize_openai_chat_effort),
            None,
        ),
        ChatReasoningStyle::DeepSeekThinking => (
            None,
            Some(WireDeepSeekThinking {
                kind: if request.thinking.is_enabled() {
                    "enabled"
                } else {
                    "disabled"
                },
            }),
        ),
        ChatReasoningStyle::None => (None, None),
    };

    let allow_temp = match config.temperature_policy {
        TemperaturePolicy::AlwaysSend => true,
        TemperaturePolicy::OmitWhenReasoning => {
            !request.thinking.is_enabled()
                && config.max_tokens_field != MaxTokensField::MaxCompletionTokens
        }
        TemperaturePolicy::AlwaysOmit => false,
    };
    let temperature = if allow_temp {
        request.temperature
    } else {
        None
    };

    let prompt_cache_key = if config.send_prompt_cache_key && request.enable_prompt_cache {
        request.cache_key.as_deref()
    } else {
        None
    };

    let tools = if request.tools.is_empty() {
        None
    } else {
        Some(
            request
                .tools
                .iter()
                .map(|spec| WireOpenAiTool {
                    kind: "function",
                    function: WireOpenAiFunctionSpec {
                        name: spec.name.as_str(),
                        description: spec.description.as_str(),
                        parameters: &spec.input_schema,
                    },
                })
                .collect(),
        )
    };

    let wire_req = WireOpenAiRequest {
        model: request.model.as_str(),
        messages: wire_messages,
        stream: true,
        max_tokens,
        max_completion_tokens,
        stream_options,
        reasoning_effort,
        thinking,
        temperature,
        prompt_cache_key,
        tools,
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
    use crate::openai::{MaxTokensField, OpenAiConfig, SystemRole, TemperaturePolicy};

    #[test]
    fn encode_request_body_matches_build_request_body_across_variants() {
        let cid1 = ToolCallId::new("call_1").unwrap();
        let cid2 = ToolCallId::new("call_2").unwrap();
        let req = ModelRequest {
            model: "deepseek-flash".to_owned(),
            system_prompt: "You are concise.".to_owned(),
            messages: vec![
                Message::new(Role::System, vec![ContentBlock::text("Extra system")]),
                Message::user_text("Plain user"),
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::text("With media"),
                        ContentBlock::Image {
                            media_type: "image/png".to_owned(),
                            source: MediaSource::Base64 {
                                data: "AQID".to_owned(),
                            },
                            detail: Some("low".to_owned()),
                        },
                        ContentBlock::Document {
                            media_type: "application/pdf".to_owned(),
                            source: MediaSource::Base64 {
                                data: "JVBERi0=".to_owned(),
                            },
                            title: Some("a.pdf".to_owned()),
                            extracted_text: None,
                        },
                        ContentBlock::Document {
                            media_type: "text/plain".to_owned(),
                            source: MediaSource::Base64 {
                                data: "abc".to_owned(),
                            },
                            title: None,
                            extracted_text: Some("doc text".to_owned()),
                        },
                    ],
                ),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "step 1".to_owned(),
                        signature: None,
                        redacted: false,
                    },
                    ContentBlock::ToolUse {
                        id: cid1.clone(),
                        name: "read".to_owned(),
                        input: json!({"path": "a.rs"}),
                    },
                    ContentBlock::ToolUse {
                        id: cid2.clone(),
                        name: "bad".to_owned(),
                        input: json!(42),
                    },
                ]),
                Message::tool_results(vec![
                    ContentBlock::tool_result_text(cid1, "ok", false),
                    ContentBlock::ToolResult {
                        tool_use_id: cid2,
                        content: vec![
                            ToolOutputBlock::text("failed"),
                            ToolOutputBlock::image_base64("image/png", "AAEC", None),
                        ],
                        is_error: true,
                    },
                ]),
                Message::assistant(vec![ContentBlock::text("done")]),
            ],
            tools: vec![ToolSpec {
                name: "read".to_owned(),
                description: "Read file".to_owned(),
                input_schema: json!({"type": "object"}),
                capability: CapabilityKind::FsRead,
                concurrency: ConcurrencySafety::ReadOnlyParallel,
            }],
            max_tokens: 4_096,
            temperature: Some(0.5),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Standard,
            cache_key: Some("sess-1".to_owned()),
        };

        for cfg in [
            OpenAiConfig::deepseek("sk-ds"),
            OpenAiConfig::new("sk-oai")
                .with_system_role(SystemRole::Developer)
                .with_max_tokens_field(MaxTokensField::MaxCompletionTokens)
                .with_temperature_policy(TemperaturePolicy::AlwaysSend),
            OpenAiConfig::local("http://localhost:11434/v1"),
        ] {
            let expected = build_request_body(&req, &cfg);
            let encoded = encode_request_body(&req, &cfg).unwrap();
            let actual: Value = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(actual, expected);
        }
    }
}
