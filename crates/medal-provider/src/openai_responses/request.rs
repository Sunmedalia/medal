use std::borrow::Cow;

use medal_core::{
    CacheTtl, ModelRequest, ReasoningEffort, ThinkingConfig, ThinkingDisplay, ThinkingMode,
};
use medal_protocol::{ContentBlock, Message, Role};
use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use super::OpenAiResponsesConfig;
use crate::http::{
    NormalizedToolInput, estimate_request_json_capacity, is_openai_official_base_url,
    join_text_blocks_cow, render_tool_output_with_status_cow, resolve_media_to_data_url_cow,
    serialize_json_with_capacity,
};
#[cfg(test)]
use crate::http::{
    join_text_blocks, normalize_tool_use_input, render_tool_output_with_status,
    resolve_media_to_data_url,
};

/// 将标准 [`ModelRequest`] 转换为 OpenAI Responses API JSON 请求体。
#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[derive(Serialize)]
struct WireResponsesTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

#[derive(Serialize)]
struct WireResponsesReasoning {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum WireResponsesPart<'a> {
    #[serde(rename = "input_text")]
    Text { text: Cow<'a, str> },
    #[serde(rename = "input_image")]
    Image {
        image_url: Cow<'a, str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'a str>,
    },
    #[serde(rename = "input_file")]
    File {
        filename: &'a str,
        file_data: Cow<'a, str>,
    },
}

#[derive(Serialize)]
struct WireSummaryText<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireReasoningSummary<'a> {
    Empty([WireSummaryText<'a>; 0]),
    One([WireSummaryText<'a>; 1]),
}

#[derive(Serialize)]
struct WireOutputText<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireToolOutput<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<WireResponsesPart<'a>>),
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireResponsesInputItem<'a> {
    RoleText {
        role: &'static str,
        content: Cow<'a, str>,
    },
    UserParts {
        role: &'static str,
        content: Vec<WireResponsesPart<'a>>,
    },
    Reasoning {
        #[serde(rename = "type")]
        kind: &'static str,
        summary: WireReasoningSummary<'a>,
        encrypted_content: &'a str,
    },
    AssistantMessage {
        #[serde(rename = "type")]
        kind: &'static str,
        role: &'static str,
        content: [WireOutputText<'a>; 1],
    },
    FunctionCall {
        #[serde(rename = "type")]
        kind: &'static str,
        call_id: &'a str,
        name: &'a str,
        arguments: String,
    },
    FunctionCallOutput {
        #[serde(rename = "type")]
        kind: &'static str,
        call_id: &'a str,
        output: WireToolOutput<'a>,
    },
}

#[derive(Serialize)]
struct WireResponsesRequest<'a> {
    model: &'a str,
    stream: bool,
    store: bool,
    max_output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    input: Vec<WireResponsesInputItem<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<WireResponsesTool<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<WireResponsesReasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include: Option<[&'static str; 1]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

fn append_wire_responses_user_item<'a>(
    blocks: &'a [ContentBlock],
    items: &mut Vec<WireResponsesInputItem<'a>>,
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
                    parts.push(WireResponsesPart::Text {
                        text: Cow::Borrowed(text.as_str()),
                    });
                }
                ContentBlock::Image {
                    media_type,
                    source,
                    detail,
                } => {
                    if let Some(url) = resolve_media_to_data_url_cow(media_type, source) {
                        parts.push(WireResponsesPart::Image {
                            image_url: url,
                            detail: detail.as_deref(),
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
                        parts.push(WireResponsesPart::File {
                            filename: title.as_deref().unwrap_or("document.pdf"),
                            file_data: data_url,
                        });
                    } else if let Some(text) = extracted_text {
                        let label = title.as_deref().unwrap_or(media_type.as_str());
                        parts.push(WireResponsesPart::Text {
                            text: Cow::Owned(format!("[Document: {label}]\n{text}")),
                        });
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            items.push(WireResponsesInputItem::UserParts {
                role: "user",
                content: parts,
            });
        }
    } else {
        let text = join_text_blocks_cow(blocks);
        if !text.is_empty() {
            items.push(WireResponsesInputItem::RoleText {
                role: "user",
                content: text,
            });
        }
    }
}

fn append_wire_responses_tool_items<'a>(
    blocks: &'a [ContentBlock],
    items: &mut Vec<WireResponsesInputItem<'a>>,
) {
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
                let mut parts = Vec::with_capacity(content.len());
                let text = render_tool_output_with_status_cow(content, *is_error);
                if !text.is_empty() {
                    parts.push(WireResponsesPart::Text { text });
                }
                for item in content {
                    if let medal_protocol::ToolOutputBlock::Image {
                        media_type, source, ..
                    } = item
                        && let Some(url) = resolve_media_to_data_url_cow(media_type, source)
                    {
                        parts.push(WireResponsesPart::Image {
                            image_url: url,
                            detail: None,
                        });
                    }
                }
                items.push(WireResponsesInputItem::FunctionCallOutput {
                    kind: "function_call_output",
                    call_id: tool_use_id.as_str(),
                    output: WireToolOutput::Parts(parts),
                });
            } else {
                items.push(WireResponsesInputItem::FunctionCallOutput {
                    kind: "function_call_output",
                    call_id: tool_use_id.as_str(),
                    output: WireToolOutput::Text(render_tool_output_with_status_cow(
                        content, *is_error,
                    )),
                });
            }
        }
    }
}

fn append_wire_assistant_items<'a>(
    msg: &'a Message,
    items: &mut Vec<WireResponsesInputItem<'a>>,
) -> Result<(), serde_json::Error> {
    for block in &msg.content {
        match block {
            ContentBlock::Thinking {
                text,
                signature: Some(enc),
                ..
            } => {
                let summary = if text.is_empty() {
                    WireReasoningSummary::Empty([])
                } else {
                    WireReasoningSummary::One([WireSummaryText {
                        kind: "summary_text",
                        text: text.as_str(),
                    }])
                };
                items.push(WireResponsesInputItem::Reasoning {
                    kind: "reasoning",
                    summary,
                    encrypted_content: enc.as_str(),
                });
            }
            ContentBlock::Text { text } if !text.is_empty() => {
                items.push(WireResponsesInputItem::AssistantMessage {
                    kind: "message",
                    role: "assistant",
                    content: [WireOutputText {
                        kind: "output_text",
                        text: text.as_str(),
                    }],
                });
            }
            ContentBlock::ToolUse { id, name, input } => {
                let arguments = serde_json::to_string(&NormalizedToolInput::new(input))?;
                items.push(WireResponsesInputItem::FunctionCall {
                    kind: "function_call",
                    call_id: id.as_str(),
                    name: name.as_str(),
                    arguments,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn build_wire_input_items(
    messages: &[Message],
) -> Result<Vec<WireResponsesInputItem<'_>>, serde_json::Error> {
    let mut items = Vec::with_capacity(messages.len());
    for msg in messages {
        match msg.role {
            Role::System => {
                let text = join_text_blocks_cow(&msg.content);
                if !text.is_empty() {
                    items.push(WireResponsesInputItem::RoleText {
                        role: "developer",
                        content: text,
                    });
                }
            }
            Role::User => append_wire_responses_user_item(&msg.content, &mut items),
            Role::Assistant => append_wire_assistant_items(msg, &mut items)?,
            Role::Tool => append_wire_responses_tool_items(&msg.content, &mut items),
        }
    }
    Ok(items)
}

fn build_wire_reasoning(thinking: &ThinkingConfig, model: &str) -> Option<WireResponsesReasoning> {
    let effort = thinking
        .effort
        .map(|eff| normalize_responses_effort(eff, model));
    let summary = matches!(
        thinking.mode,
        ThinkingMode::Adaptive {
            display: ThinkingDisplay::Summarized,
        }
    )
    .then_some("auto");
    if effort.is_none() && summary.is_none() {
        None
    } else {
        Some(WireResponsesReasoning { effort, summary })
    }
}

/// 零 DOM 流式序列化 OpenAI Responses API JSON 请求字节（与 [`build_request_body`] 语义完全等价）。
pub(crate) fn encode_request_body(
    request: &ModelRequest,
    config: &OpenAiResponsesConfig,
) -> Result<Vec<u8>, serde_json::Error> {
    let instructions =
        (!request.system_prompt.is_empty()).then_some(request.system_prompt.as_str());
    let input = build_wire_input_items(&request.messages)?;

    let tools = if request.tools.is_empty() {
        None
    } else {
        Some(
            request
                .tools
                .iter()
                .map(|spec| WireResponsesTool {
                    kind: "function",
                    name: spec.name.as_str(),
                    description: spec.description.as_str(),
                    parameters: &spec.input_schema,
                })
                .collect(),
        )
    };

    let reasoning = build_wire_reasoning(&request.thinking, &request.model);
    let include = (!config.store && config.include_encrypted_reasoning)
        .then_some(["reasoning.encrypted_content"]);

    let (prompt_cache_key, prompt_cache_retention) = if request.enable_prompt_cache {
        let key = request.cache_key.as_deref();
        let send_retention = config
            .send_extended_cache_retention
            .unwrap_or_else(|| is_openai_official_base_url(&config.base_url));
        let retention = (send_retention
            && request.cache_ttl == CacheTtl::Extended
            && !config.extended_cache_retention.is_empty())
        .then_some(config.extended_cache_retention.as_str());
        (key, retention)
    } else {
        (None, None)
    };

    let temperature = if !config.omit_temperature && !request.thinking.is_enabled() {
        request.temperature
    } else {
        None
    };

    let wire_req = WireResponsesRequest {
        model: request.model.as_str(),
        stream: true,
        store: config.store,
        max_output_tokens: request.max_tokens,
        instructions,
        input,
        tools,
        reasoning,
        include,
        prompt_cache_key,
        prompt_cache_retention,
        service_tier: config.service_tier.as_deref(),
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
    use crate::openai_responses::OpenAiResponsesConfig;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn encode_request_body_matches_build_request_body_across_variants() {
        let cid1 = ToolCallId::new("call_1").unwrap();
        let cid2 = ToolCallId::new("call_2").unwrap();
        let req = ModelRequest {
            model: "gpt-6.3-astra".to_owned(),
            system_prompt: "System instructions".to_owned(),
            messages: vec![
                Message::new(Role::System, vec![ContentBlock::text("Dev message")]),
                Message::user_text("Hello"),
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::text("Media turn"),
                        ContentBlock::Image {
                            media_type: "image/png".to_owned(),
                            source: MediaSource::Base64 {
                                data: "AQID".to_owned(),
                            },
                            detail: Some("high".to_owned()),
                        },
                        ContentBlock::Document {
                            media_type: "application/pdf".to_owned(),
                            source: MediaSource::Base64 {
                                data: "JVBERi0=".to_owned(),
                            },
                            title: Some("doc.pdf".to_owned()),
                            extracted_text: None,
                        },
                        ContentBlock::Document {
                            media_type: "text/plain".to_owned(),
                            source: MediaSource::Base64 {
                                data: "abc".to_owned(),
                            },
                            title: None,
                            extracted_text: Some("extracted".to_owned()),
                        },
                    ],
                ),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "summary text".to_owned(),
                        signature: Some("enc_1".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::Thinking {
                        text: String::new(),
                        signature: Some("enc_2".to_owned()),
                        redacted: true,
                    },
                    ContentBlock::text("Calling tool"),
                    ContentBlock::ToolUse {
                        id: cid1.clone(),
                        name: "read".to_owned(),
                        input: json!({"path": "Cargo.toml"}),
                    },
                    ContentBlock::ToolUse {
                        id: cid2.clone(),
                        name: "bad".to_owned(),
                        input: json!(["invalid"]),
                    },
                ]),
                Message::tool_results(vec![
                    ContentBlock::tool_result_text(cid1, "ok", false),
                    ContentBlock::ToolResult {
                        tool_use_id: cid2,
                        content: vec![
                            ToolOutputBlock::text("boom"),
                            ToolOutputBlock::image_base64("image/webp", "AQID", None),
                        ],
                        is_error: true,
                    },
                ]),
            ],
            tools: vec![ToolSpec {
                name: "read".to_owned(),
                description: "Read file".to_owned(),
                input_schema: json!({"type": "object"}),
                capability: CapabilityKind::FsRead,
                concurrency: ConcurrencySafety::ReadOnlyParallel,
            }],
            max_tokens: 8_192,
            temperature: Some(0.5),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: Some("sess-resp".to_owned()),
        };

        let cfg_official = OpenAiResponsesConfig::new("sk-oai").with_service_tier("fast");
        let expected = build_request_body(&req, &cfg_official);
        let encoded = encode_request_body(&req, &cfg_official).unwrap();
        let actual: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(actual, expected);

        let mut req_temp = req;
        req_temp.thinking = ThinkingConfig::disabled();
        let cfg_custom = OpenAiResponsesConfig::new("sk-oai")
            .with_base_url("https://proxy.example.com/v1")
            .with_store(true)
            .with_omit_temperature(false);
        let expected = build_request_body(&req_temp, &cfg_custom);
        let encoded = encode_request_body(&req_temp, &cfg_custom).unwrap();
        let actual: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(actual, expected);
    }
}
