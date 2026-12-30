//! 模型名称消歧和补全。
use medal_protocol::model::ModelOption;
fn model_needs_provider_qualification(options: &[ModelOption], opt: &ModelOption) -> bool {
    let dup = options
        .iter()
        .filter(|other| other.model_id == opt.model_id)
        .count()
        > 1;
    if dup {
        return true;
    }
    if !matches!(
        opt.provider_id.as_str(),
        "anthropic" | "openai" | "deepseek"
    ) {
        return true;
    }
    let lower = opt.model_id.to_ascii_lowercase();
    let inferred =
        if lower.starts_with("claude-") || lower.contains("opus") || lower.contains("sonnet") {
            "anthropic"
        } else if lower.starts_with("gpt-")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
            || lower.starts_with("chatgpt-")
        {
            "openai"
        } else if lower.contains("deepseek") {
            "deepseek"
        } else if lower.starts_with("gemini") {
            "google"
        } else {
            return false;
        };
    opt.provider_id != inferred
}

pub fn completion_ids(options: &[ModelOption]) -> (Vec<String>, Vec<String>) {
    let mut ids = Vec::new();
    let mut qualified = Vec::new();
    for m in options.iter().filter(|m| m.auth_ready) {
        let q = format!("{}/{}", m.provider_id, m.model_id);
        qualified.push(q.clone());
        if model_needs_provider_qualification(options, m) {
            ids.push(q);
        } else {
            ids.push(m.model_id.clone());
        }
    }
    ids.sort();
    ids.dedup();
    qualified.sort();
    qualified.dedup();
    (ids, qualified)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(provider_id: &str, model_id: &str) -> ModelOption {
        ModelOption {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            display_name: model_id.to_owned(),
            protocol: medal_protocol::WireProtocol::OpenAiChat,
            context_window: 128_000,
            max_output_tokens: 8_192,
            supports_thinking: false,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: true,
            auth_tag: None,
        }
    }

    #[test]
    fn completion_ids_qualifies_cross_provider_gemini_and_opus_models() {
        let options = vec![
            opt("openai", "gpt-5"),
            opt("openai", "gemini-2.5-pro"),
            opt("openai", "my-opus-custom"),
        ];
        let (ids, _) = completion_ids(&options);
        assert!(ids.contains(&"gpt-5".to_owned()));
        assert!(ids.contains(&"openai/gemini-2.5-pro".to_owned()));
        assert!(ids.contains(&"openai/my-opus-custom".to_owned()));
    }
}
