//! OpenAI 兼容网关的端点拼接与单模型元数据发现。
use std::time::Duration;

use medal_core::ProviderError;
use reqwest::Url;
use serde_json::Value;

use crate::{CatalogModelEntry, ModelPricing};

/// 裸网关地址默认使用 /v1。保留显式版本、代理前缀和 DeepSeek 原生根路径。
pub(crate) fn endpoint(base: &str, resource: &str) -> Result<Url, ProviderError> {
    let mut url = Url::parse(base).map_err(|err| ProviderError::InvalidRequest {
        message: format!("invalid gateway URL: {err}"),
    })?;
    let path = url.path().trim_end_matches('/');
    let prefix = if path.is_empty() && url.host_str() != Some("api.deepseek.com") {
        "/v1"
    } else {
        path
    };
    url.set_path(&format!("{prefix}/{resource}"));
    Ok(url)
}

/// 仅读取匹配模型的能力和价格，不接收网关提供的路由、凭据或权限配置。
pub async fn discover_gateway_model(
    entry: &CatalogModelEntry,
    api_key: Option<&str>,
) -> Result<Option<CatalogModelEntry>, ProviderError> {
    let Some(base) = &entry.base_url else {
        return Ok(None);
    };
    let url = endpoint(base, "models")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| crate::http::map_reqwest_error(&err))?;
    let mut req = client.get(url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let mut resp = req
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|err| crate::http::map_reqwest_error(&err))?;
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| crate::http::map_reqwest_error(&err))?
    {
        if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
            return Err(ProviderError::InvalidRequest {
                message: "gateway model list exceeds 4 MiB".to_owned(),
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    let data = serde_json::from_slice(&bytes).map_err(|err| ProviderError::InvalidRequest {
        message: format!("invalid gateway model list: {err}"),
    })?;
    Ok(merge_model(entry, &data))
}

fn merge_model(entry: &CatalogModelEntry, data: &Value) -> Option<CatalogModelEntry> {
    let model = data["data"]
        .as_array()?
        .iter()
        .find(|m| m["id"].as_str() == Some(&entry.model_id))?;
    let mut merged = entry.clone();
    let caps = &mut merged.capabilities;
    let limit = |field: &str| model[field].as_u64().filter(|v| *v > 0);
    if let Some(n) = ["context_window", "context_length", "max_input_tokens"]
        .into_iter()
        .find_map(limit)
    {
        caps.context_window = n;
    }
    if let Some(n) = limit("max_output_tokens") {
        caps.max_output_tokens = n;
    }
    if let Some(value) = model["reasoning"].as_bool() {
        caps.supports_thinking = value;
    }
    if let Some(value) = model["tool_call"].as_bool() {
        caps.supports_tool_use = value;
    }
    if let Some(pricing) = parse_token_prices(&model["pricing"]) {
        merged.pricing = Some(pricing);
    }
    Some(merged)
}

// 网关的 prompt/completion 单位为美元/token，目录和账单使用美元/百万 token。
fn parse_token_prices(pricing: &Value) -> Option<ModelPricing> {
    let rate = |name: &str| {
        let value = &pricing[name];
        let number = value
            .as_f64()
            .or_else(|| value.as_str()?.parse::<f64>().ok())?;
        let price = number * 1_000_000.0;
        (price.is_finite() && price >= 0.0).then_some(price)
    };
    Some(ModelPricing {
        input_per_mtok: rate("prompt")?,
        output_per_mtok: rate("completion")?,
        cache_read_per_mtok: rate("input_cache_read"),
        cache_write_per_mtok: rate("input_cache_write"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ModelCatalog;
    use serde_json::json;

    #[test]
    fn gateway_paths_preserve_custom_prefixes_and_native_deepseek() {
        for (base, expected) in [
            ("http://localhost:3425/", "/v1/responses"),
            ("http://localhost:3425/v1", "/v1/responses"),
            ("https://example.org/proxy/v2/", "/proxy/v2/responses"),
            ("https://api.deepseek.com", "/responses"),
        ] {
            assert_eq!(endpoint(base, "responses").unwrap().path(), expected);
        }
    }

    #[test]
    fn model_lookup_is_exact_and_accepts_decimal_strings() {
        let catalog = ModelCatalog::builtin();
        let seed = catalog.lookup(None, "deepseek-flash").unwrap();
        let mut list = json!({"data":[{"id":"another","context_length":1_000_000,
            "max_output_tokens":393_216,"pricing":{"prompt":"0.00000015","completion":"0.0000006","input_cache_read":"0.000000003"}}]});
        assert!(merge_model(seed, &list).is_none());
        list["data"][0]["id"] = json!(seed.model_id);
        let found = merge_model(seed, &list).unwrap();
        assert_eq!(found.recommended_budget().context_window, 1_000_000);
        assert_eq!(found.capabilities.max_output_tokens, 393_216);
        let pricing = found.pricing.unwrap();
        assert!((pricing.cache_read_per_mtok.unwrap() - 0.003).abs() < 1e-10);
        assert!((pricing.input_per_mtok - 0.15).abs() < 1e-10);
        assert!((pricing.output_per_mtok - 0.60).abs() < 1e-10);
    }
}
