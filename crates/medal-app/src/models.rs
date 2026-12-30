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
    let inferred = if lower.starts_with("claude-") {
        "anthropic"
    } else if lower.starts_with("gpt-")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || lower.starts_with("chatgpt-")
    {
        "openai"
    } else if lower.starts_with("deepseek-") {
        "deepseek"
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
