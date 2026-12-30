use medal_core::ReasoningEffort;

use super::AnthropicConfig;
use crate::http::looks_like_context_overflow;

pub(super) fn should_attempt_legacy_2023_fallback(
    status: reqwest::StatusCode,
    err_body: &str,
) -> bool {
    if looks_like_context_overflow(err_body) {
        return false;
    }
    match status.as_u16() {
        401 | 403 => true,
        400 => {
            let lower = err_body.to_ascii_lowercase();
            lower.contains("anthropic-version")
                || lower.contains("anthropic_version")
                || lower.contains("unsupported version")
                || lower.contains("invalid version")
                || lower.contains("2026-10-21")
                || lower.contains("adaptive")
                || lower.contains("output_config")
                || lower.contains("effort")
                || lower.contains("ttl")
                || lower.contains("extra inputs")
                || lower.contains("x-api-key")
        }
        _ => false,
    }
}

fn parse_api_version_date(api_version: &str) -> Option<(u32, u32, u32)> {
    let trimmed = api_version.trim();
    // 支持纯 "YYYY-MM-DD" 与云厂商前缀形式（如 "bedrock-2023-05-31"、"vertex-2023-10-16"）
    let date_str = match trimmed.len().cmp(&10) {
        std::cmp::Ordering::Equal => trimmed,
        std::cmp::Ordering::Greater => {
            let split_at = trimmed.len() - 10;
            let prefix = trimmed.get(..split_at)?;
            if !prefix.ends_with('-') {
                return None;
            }
            trimmed.get(split_at..)?
        }
        std::cmp::Ordering::Less => return None,
    };

    let bytes = date_str.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: u32 = date_str[0..4].parse().ok()?;
    let month: u32 = date_str[5..7].parse().ok()?;
    let day: u32 = date_str[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

pub(super) fn is_legacy_2023_api_version(api_version: &str) -> bool {
    parse_api_version_date(api_version).is_none_or(|date| date < (2026, 10, 21))
}

pub(super) fn allows_extended_cache_ttl(config: &AnthropicConfig) -> bool {
    !is_legacy_2023_api_version(&config.api_version)
        || config
            .beta_headers
            .iter()
            .any(|h| h.to_ascii_lowercase().contains("extended-cache-ttl"))
}

pub(super) fn normalize_anthropic_effort(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        // Anthropic 2026-10-21 支持 low/medium/high/max，未定义 xhigh 时降级为 high
        ReasoningEffort::High | ReasoningEffort::XHigh => "high",
        ReasoningEffort::Max => "max",
    }
}
