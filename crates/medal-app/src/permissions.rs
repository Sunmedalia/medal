//! Permission rule parsing and selection.
use crate::error::AppError;
use medal_core::{PolicyAction, PolicyRule};
use medal_protocol::CapabilityKind;
fn parse_capability_kind(raw: &str) -> Result<Option<CapabilityKind>, AppError> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "*" | "any" | "all" => Ok(None),
        "pure" => Ok(Some(CapabilityKind::Pure)),
        "fs_read" | "read" => Ok(Some(CapabilityKind::FsRead)),
        "fs_write" | "write" => Ok(Some(CapabilityKind::FsWrite)),
        "process_exec" | "shell" | "exec" => Ok(Some(CapabilityKind::ProcessExec)),
        "network" | "net" => Ok(Some(CapabilityKind::Network)),
        "mcp_external" | "mcp" => Ok(Some(CapabilityKind::McpExternal)),
        "subagent" => Ok(Some(CapabilityKind::Subagent)),
        other => Err(AppError::Parse(format!(
            "unknown capability '{other}'; expected pure, fs_read, fs_write, process_exec, network, mcp_external, subagent, or *"
        ))),
    }
}

/// 解析 `/permissions add <allow|ask|deny|hard-deny> <capability> [pattern]` 参数为 [`PolicyRule`]。
pub fn parse_add_permission_rule(raw: &str) -> Result<PolicyRule, AppError> {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    if tokens.len() < 2 || tokens.len() > 3 {
        return Err(AppError::Parse(
            "usage: /permissions add <allow|ask|deny|hard-deny> <capability> [tool_pattern]"
                .to_owned(),
        ));
    }
    let (action, hard_deny, action_slug) = match tokens[0].to_ascii_lowercase().as_str() {
        "allow" => (PolicyAction::Allow, false, "allow"),
        "ask" => (PolicyAction::Ask, false, "ask"),
        "deny" => (PolicyAction::Deny, false, "deny"),
        "hard-deny" | "hard_deny" => (PolicyAction::Deny, true, "hard-deny"),
        other => {
            return Err(AppError::Parse(format!(
                "unknown permission action '{other}'; expected allow, ask, deny, or hard-deny"
            )));
        }
    };
    let capability = parse_capability_kind(tokens[1])?;
    let tool_pattern = tokens
        .get(2)
        .copied()
        .filter(|pat| !pat.is_empty() && *pat != "*")
        .map(str::to_owned);
    if capability.is_none() && tool_pattern.is_none() {
        return Err(AppError::Parse(
            "wildcard capability '*' requires an explicit tool pattern (e.g. 'shell_*')".to_owned(),
        ));
    }
    let cap_slug = tokens[1]
        .trim()
        .to_ascii_lowercase()
        .replace('_', "-")
        .replace('*', "any");
    let id = match &tool_pattern {
        Some(pat) => {
            let safe_pat: String = pat
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect();
            format!("user-{action_slug}-{cap_slug}-{safe_pat}")
        }
        None => format!("user-{action_slug}-{cap_slug}"),
    };
    Ok(PolicyRule {
        id,
        tool_pattern,
        capability,
        action,
        hard_deny,
        reason: Some("configured via /permissions".to_owned()),
    })
}

pub fn unique_rule_id(base: &str, existing: &[PolicyRule]) -> String {
    let base_clean = if base.trim().is_empty() {
        "user-rule"
    } else {
        base.trim()
    };
    if !existing.iter().any(|r| r.id == base_clean) {
        return base_clean.to_owned();
    }
    let mut seq = 2usize;
    loop {
        let candidate = format!("{base_clean}-{seq}");
        if !existing.iter().any(|r| r.id == candidate) {
            return candidate;
        }
        seq = seq.saturating_add(1);
    }
}

pub fn select_rule(rules: &[PolicyRule], selector: &str) -> Result<PolicyRule, AppError> {
    let trimmed = selector.trim();
    let target_rule = if let Ok(one_based) = trimmed.parse::<usize>() {
        if one_based == 0 || one_based > rules.len() {
            return Err(AppError::Parse(format!(
                "rule index {one_based} out of range (1..={})",
                rules.len()
            )));
        }
        rules[one_based - 1].clone()
    } else {
        rules
            .iter()
            .find(|r| r.id == trimmed)
            .cloned()
            .ok_or_else(|| AppError::Parse(format!("permission rule '{trimmed}' not found")))?
    };

    Ok(target_rule)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_add_permission_rule_validates_actions_capabilities_and_patterns() {
        let r1 = parse_add_permission_rule("allow fs_write write_file").unwrap();
        assert_eq!(r1.action, PolicyAction::Allow);
        assert_eq!(r1.capability, Some(CapabilityKind::FsWrite));
        assert_eq!(r1.tool_pattern.as_deref(), Some("write_file"));
        assert!(!r1.hard_deny);

        let r2 = parse_add_permission_rule("deny process-exec").unwrap();
        assert_eq!(r2.action, PolicyAction::Deny);
        assert_eq!(r2.capability, Some(CapabilityKind::ProcessExec));
        assert_eq!(r2.tool_pattern, None);
        assert!(!r2.hard_deny);

        let r3 = parse_add_permission_rule("hard-deny * shell_*").unwrap();
        assert_eq!(r3.action, PolicyAction::Deny);
        assert_eq!(r3.capability, None);
        assert_eq!(r3.tool_pattern.as_deref(), Some("shell_*"));
        assert!(r3.hard_deny);

        assert!(parse_add_permission_rule("allow *").is_err());
        assert!(parse_add_permission_rule("allow bogus_cap").is_err());
        assert!(parse_add_permission_rule("nope fs_read").is_err());
        assert!(parse_add_permission_rule("allow").is_err());
    }
}
