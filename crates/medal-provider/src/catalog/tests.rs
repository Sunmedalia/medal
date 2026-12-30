use std::time::Duration;

use medal_core::ProviderCapabilities;
use medal_protocol::TokenUsage;
use serde_json::Value;

use super::{
    CatalogModelEntry, ModelCatalog, ProviderBuildOptions, build_provider_from_catalog_entry,
    build_provider_from_catalog_entry_with_options, uses_openai_modern_chat_dialect,
};
use crate::http::HttpClientConfig;
use crate::preset::WireProtocol;

const SAMPLE_MODELS_DEV_JSON: &str = r#"{
    "anthropic": {
        "id": "anthropic",
        "npm": "@ai-sdk/anthropic",
        "env": ["ANTHROPIC_API_KEY"],
        "models": {
            "claude-opus-5-6": {
                "name": "Claude Opus 5.6",
                "reasoning": true,
                "tool_call": true,
                "temperature": false,
                "limit": { "context": 1000000, "output": 128000 },
                "cost": { "input": 4, "output": 20, "cache_read": 0.2, "cache_write": 5 }
            }
        }
    },
    "openai": {
        "id": "openai",
        "npm": "@ai-sdk/openai",
        "env": ["OPENAI_API_KEY"],
        "models": {
            "gpt-6.3-astra": {
                "name": "GPT-6.3 Astra",
                "reasoning": true,
                "tool_call": true,
                "temperature": false,
                "limit": { "context": 1050000, "output": 128000 },
                "cost": { "input": 8, "output": 40, "cache_read": 0.4, "cache_write": 10 }
            }
        }
    },
    "deepseek": {
        "id": "deepseek",
        "api": "https://api.deepseek.com",
        "npm": "@ai-sdk/openai-compatible",
        "env": ["DEEPSEEK_API_KEY"],
        "models": {
            "deepseek-flash": {
                "name": "DeepSeek V4.1 Flash",
                "reasoning": true,
                "tool_call": true,
                "temperature": true,
                "interleaved": { "field": "reasoning_content" },
                "limit": { "context": 1000000, "output": 65536 },
                "cost": { "input": 0.5, "output": 2.0, "cache_read": 0.05 }
            }
        }
    },
    "openrouter": {
        "id": "openrouter",
        "api": "https://openrouter.ai/api/v1",
        "npm": "@ai-sdk/openai-compatible",
        "env": ["OPENROUTER_API_KEY"],
        "models": {
            "deepseek/deepseek-v4.1-flash-1214": {
                "name": "DeepSeek V4.1 Flash 1214 (OpenRouter)",
                "reasoning": true,
                "tool_call": true,
                "temperature": true,
                "interleaved": { "field": "reasoning_content" },
                "limit": { "context": 1000000, "output": 65536 },
                "cost": { "input": 0.6, "output": 2.2 }
            }
        }
    }
}"#;

#[test]
fn parses_models_dev_json_infers_dialects_and_computes_usd_cost() {
    let parsed = ModelCatalog::from_models_dev_json(SAMPLE_MODELS_DEV_JSON).unwrap();
    assert_eq!(parsed.len(), 4);

    let opus = parsed.lookup(None, "claude-opus-5-6").unwrap();
    assert_eq!(opus.protocol, WireProtocol::AnthropicMessages);
    assert_eq!(opus.capabilities.context_window, 1_000_000);
    assert!(!opus.supports_temperature);

    let astra = parsed.lookup(None, "gpt-6.3-astra").unwrap();
    assert_eq!(astra.protocol, WireProtocol::OpenAiResponses);
    assert_eq!(
        astra.recommended_budget().compaction_trigger_tokens(),
        240_000
    );

    let ds = parsed.lookup(None, "deepseek-flash").unwrap();
    assert_eq!(ds.protocol, WireProtocol::OpenAiChat);
    assert!(ds.preserve_reasoning_content);

    let or_ds = parsed
        .lookup(None, "deepseek/deepseek-v4.1-flash-1214")
        .unwrap();
    assert_eq!(or_ds.provider_id, "openrouter");
    assert!(or_ds.preserve_reasoning_content);

    let pricing = opus.pricing.unwrap();
    let usd = pricing.estimate_cost_usd(TokenUsage {
        input_tokens: 500_000,
        output_tokens: 100_000,
        cache_read_tokens: 1_000_000,
        cache_write_tokens: 200_000,
    });
    // 0.5*4 + 0.1*20 + 1*0.2 + 0.2*5 = 2.0 + 2.0 + 0.2 + 1.0 = 5.2
    assert!((usd - 5.2).abs() < 1e-9);
}

#[test]
fn builtin_merge_overlay_and_slash_lookup_work_cleanly() {
    let mut catalog = ModelCatalog::builtin();
    let overlay = ModelCatalog::from_models_dev_json(SAMPLE_MODELS_DEV_JSON).unwrap();
    catalog.merge_overlay(overlay);

    assert!(catalog.lookup(None, "anthropic/claude-opus-5-6").is_some());
    let astra = catalog.lookup(Some("openai"), "gpt-6.3-astra").unwrap();
    assert_eq!(astra.max_compaction_trigger_tokens, Some(240_000));
    assert!(catalog.list_entries(Some("deepseek")).len() >= 2);
}

#[test]
fn unknown_provider_without_endpoint_does_not_default_to_openai() {
    let catalog =
        ModelCatalog::from_models_dev_json(r#"{"gateway":{"models":{"model":{}}}}"#).unwrap();
    let entry = catalog.lookup(Some("gateway"), "model").unwrap();
    assert!(build_provider_from_catalog_entry(entry, Some("test".to_owned()), None).is_err());
}

#[test]
fn builds_providers_from_catalog_including_keyless_local_proxy() {
    let catalog = ModelCatalog::from_models_dev_json(SAMPLE_MODELS_DEV_JSON).unwrap();
    for model in ["claude-opus-5-6", "gpt-6.3-astra", "deepseek-flash"] {
        let entry = catalog.lookup(None, model).unwrap();
        let provider =
            build_provider_from_catalog_entry(entry, Some("test-key".to_owned()), None).unwrap();
        assert_eq!(provider.capabilities(), entry.capabilities);
    }

    let ds_entry = catalog.lookup(None, "deepseek-flash").unwrap();
    let local_provider = build_provider_from_catalog_entry(
        ds_entry,
        None,
        Some("http://127.0.0.1:11434/v1".to_owned()),
    )
    .unwrap();
    assert_eq!(local_provider.capabilities(), ds_entry.capabilities);

    // 第三方目录提供商（如 openrouter）在默认端点上缺少 API Key 时不得静默跳过校验
    let or_entry = catalog
        .lookup(Some("openrouter"), "deepseek/deepseek-v4.1-flash-1214")
        .unwrap();
    assert!(
        build_provider_from_catalog_entry(
            or_entry,
            None,
            Some("https://openrouter.ai/api/v1".to_owned())
        )
        .is_err()
    );
    assert!(
        build_provider_from_catalog_entry(
            or_entry,
            Some("or-key".to_owned()),
            Some("https://openrouter.ai/api/v1".to_owned())
        )
        .is_ok()
    );
}

#[tokio::test]
async fn wires_openai_modern_chat_dialect_and_shared_client_options() {
    use futures::StreamExt;
    use medal_core::{CacheTtl, ModelRequest, ReasoningEffort, ThinkingConfig};
    use medal_protocol::Message;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    assert!(uses_openai_modern_chat_dialect("openai", "o3-mini", true));
    assert!(uses_openai_modern_chat_dialect("openai", "gpt-5", false));
    assert!(uses_openai_modern_chat_dialect(
        "openrouter",
        "openai/o4-mini",
        true
    ));
    assert!(!uses_openai_modern_chat_dialect("openai", "gpt-4o", false));
    assert!(!uses_openai_modern_chat_dialect(
        "deepseek",
        "deepseek-flash",
        true
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).await.unwrap();
        let raw_req = String::from_utf8_lossy(&buf[..n]).into_owned();
        let (head, body_str) = raw_req.split_once("\r\n\r\n").unwrap_or((&raw_req, ""));
        assert!(
            head.to_ascii_lowercase().contains("x-corp-trace: trace-42"),
            "missing extra header: {head}"
        );
        let body: Value = serde_json::from_str(body_str).unwrap();
        assert_eq!(body["messages"][0]["role"], "developer");
        assert_eq!(body["max_completion_tokens"], 512);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["reasoning_effort"], "high");

        let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    });

    let entry = CatalogModelEntry {
        provider_id: "openai".to_owned(),
        model_id: "o3-mini".to_owned(),
        display_name: "o3-mini".to_owned(),
        protocol: WireProtocol::OpenAiChat,
        base_url: Some("https://api.openai.com/v1".to_owned()),
        env_vars: vec!["OPENAI_API_KEY".to_owned()],
        capabilities: ProviderCapabilities::default(),
        preserve_reasoning_content: false,
        supports_temperature: false,
        pricing: None,
        max_compaction_trigger_tokens: None,
    };

    let base = format!("http://{addr}/v1");
    let http_cfg = HttpClientConfig::new()
        .with_idle_timeout(Duration::from_secs(30))
        .with_extra_header("X-Corp-Trace", "trace-42");
    let shared = crate::http::build_shared_http_client(&http_cfg, Some(&base)).unwrap();
    let provider = build_provider_from_catalog_entry_with_options(
        &entry,
        Some("sk-test".to_owned()),
        Some(base),
        ProviderBuildOptions::new()
            .with_http_config(http_cfg)
            .with_shared_client(shared),
    )
    .unwrap();

    let req = ModelRequest {
        model: "o3-mini".to_owned(),
        system_prompt: "Be brief.".to_owned(),
        messages: vec![Message::user_text("hi")],
        tools: Vec::new(),
        max_tokens: 512,
        temperature: Some(0.5),
        thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
        enable_prompt_cache: false,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };
    let mut stream = provider.stream(req).await.unwrap();
    let mut saw_ok = false;
    while let Some(ev) = stream.next().await {
        if matches!(ev.unwrap(), medal_core::ModelStreamEvent::TextDelta(ref s) if s == "ok") {
            saw_ok = true;
        }
    }
    assert!(saw_ok);
}
