//! 模型名称消歧和补全。
use std::collections::HashMap;

use medal_protocol::model::ModelOption;

fn starts_with_ignore_ascii_case(haystack: &str, prefix_lower: &str) -> bool {
    haystack.len() >= prefix_lower.len()
        && haystack.is_char_boundary(prefix_lower.len())
        && haystack[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower)
}

fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    let h = haystack.as_bytes();
    let p = needle_lower.as_bytes();
    h.windows(n).any(|w| w.eq_ignore_ascii_case(p))
}

fn model_needs_provider_qualification(is_duplicate: bool, opt: &ModelOption) -> bool {
    if is_duplicate {
        return true;
    }
    if !matches!(
        opt.provider_id.as_str(),
        "anthropic" | "openai" | "deepseek"
    ) {
        return true;
    }
    let id = opt.model_id.as_str();
    let inferred = if starts_with_ignore_ascii_case(id, "claude-")
        || contains_ignore_ascii_case(id, "opus")
        || contains_ignore_ascii_case(id, "sonnet")
    {
        "anthropic"
    } else if starts_with_ignore_ascii_case(id, "gpt-")
        || starts_with_ignore_ascii_case(id, "o1")
        || starts_with_ignore_ascii_case(id, "o3")
        || starts_with_ignore_ascii_case(id, "o4")
        || starts_with_ignore_ascii_case(id, "chatgpt-")
    {
        "openai"
    } else if contains_ignore_ascii_case(id, "deepseek") {
        "deepseek"
    } else if starts_with_ignore_ascii_case(id, "gemini") {
        "google"
    } else {
        return false;
    };
    opt.provider_id != inferred
}

pub fn completion_ids(options: &[ModelOption]) -> (Vec<String>, Vec<String>) {
    let mut model_counts: HashMap<&str, usize> = HashMap::with_capacity(options.len());
    for opt in options {
        *model_counts.entry(opt.model_id.as_str()).or_insert(0) += 1;
    }

    let mut ids = Vec::with_capacity(options.len());
    let mut qualified = Vec::with_capacity(options.len());
    for m in options.iter().filter(|m| m.auth_ready) {
        let q = format!("{}/{}", m.provider_id, m.model_id);
        let is_duplicate = model_counts
            .get(m.model_id.as_str())
            .is_some_and(|&count| count > 1);
        qualified.push(q.clone());
        if model_needs_provider_qualification(is_duplicate, m) {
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

    #[test]
    #[ignore = "micro-benchmark for perf comparison"]
    fn bench_completion_ids_3000_models() {
        use std::hint::black_box;
        use std::time::Instant;

        let providers = [
            "openai",
            "anthropic",
            "deepseek",
            "google",
            "openrouter",
            "together",
            "groq",
            "fireworks",
            "mistral",
            "xai",
            "azure",
            "bedrock",
            "vertex",
            "ollama",
            "custom-gw",
        ];
        let mut options = Vec::with_capacity(3_000);
        for i in 0..3_000 {
            let provider = providers[i % providers.len()];
            // ~500 overlapping model IDs across providers + 1500 unique IDs
            let model_id = if i < 1_500 {
                format!("shared-model-{:03}", i % 300)
            } else {
                format!("unique-model-{i:04}")
            };
            let mut m = opt(provider, &model_id);
            m.auth_ready = i % 3 != 0; // 2,000 auth_ready models
            options.push(m);
        }

        let mut samples = Vec::with_capacity(21);
        for _ in 0..21 {
            let start = Instant::now();
            let res = completion_ids(black_box(&options));
            samples.push(start.elapsed().as_nanos());
            black_box(res);
        }
        samples.sort_unstable();
        println!(
            "BENCH completion_ids_3000_p50_ns={}",
            samples[samples.len() / 2]
        );
    }

    fn reference_completion_ids(options: &[ModelOption]) -> (Vec<String>, Vec<String>) {
        let needs_qual = |opt: &ModelOption| -> bool {
            if options
                .iter()
                .filter(|other| other.model_id == opt.model_id)
                .count()
                > 1
            {
                return true;
            }
            if !matches!(
                opt.provider_id.as_str(),
                "anthropic" | "openai" | "deepseek"
            ) {
                return true;
            }
            let lower = opt.model_id.to_ascii_lowercase();
            let inferred = if lower.starts_with("claude-")
                || lower.contains("opus")
                || lower.contains("sonnet")
            {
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
        };

        let mut ids = Vec::new();
        let mut qualified = Vec::new();
        for m in options.iter().filter(|m| m.auth_ready) {
            let q = format!("{}/{}", m.provider_id, m.model_id);
            qualified.push(q.clone());
            if needs_qual(m) {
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

    #[test]
    fn completion_ids_matches_reference_quadratic_implementation() {
        let mut unready_dup = opt("openrouter", "gpt-5");
        unready_dup.auth_ready = false;
        let mut unready_only = opt("anthropic", "claude-hidden");
        unready_only.auth_ready = false;

        let options = vec![
            opt("openai", "gpt-5"),
            unready_dup, // duplicate model_id even though unready -> forces qualification
            opt("openai", "GPT-4O"),
            opt("openai", "O3-mini"),
            opt("openai", "ChatGPT-4o"),
            opt("openai", "my-Sonnet-proxy"),
            opt("anthropic", "CLAUDE-3-7-sonnet"),
            opt("anthropic", "custom-OPUS-v2"),
            opt("anthropic", "deepseek-r1"),
            opt("deepseek", "DeepSeek-V3"),
            opt("deepseek", "custom-unclassified"),
            opt("deepseek", "gemini-2.5-flash"),
            opt("google", "gemini-2.5-pro"),
            opt("openrouter", "llama-3.3-70b"),
            opt("openai", "模型-unicode-测试"),
            opt("anthropic", "dup-same"),
            opt("anthropic", "dup-same"),
            unready_only,
        ];

        assert_eq!(completion_ids(&options), reference_completion_ids(&options));
    }
}
