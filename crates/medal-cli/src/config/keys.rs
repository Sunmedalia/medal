const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "provider",
    "model",
    "base_url",
    "api_key_env",
    "policy_mode",
    "approval",
    "effort",
    "cache_ttl",
    "sandbox",
    "sandbox_policy",
    "session_dir",
    "system_prompt",
    "append_system_prompt",
    "load_project_memory",
    "load_skills",
    "max_tokens",
    "max_turn_steps",
    "max_subagent_steps",
    "max_turn_duration_secs",
    "subagent_timeout_secs",
    "max_provider_retries",
    "max_token_continuations",
    "max_todo_closure_nudges",
    "doom_loop_warn_threshold",
    "doom_loop_break_threshold",
    "max_consecutive_error_steps",
    "synthesize_on_max_steps",
    "strict_read_before_edit",
    "resume",
    "policy_rules",
    "extra_headers",
    "api_version",
    "ca_cert_path",
    "proxy_url",
    "connect_timeout_secs",
    "idle_timeout_secs",
    "request_timeout_secs",
    "tui",
    "models",
];

const KNOWN_RESUME_KEYS: &[&str] = &[
    "restore_model",
    "restore_effort",
    "restore_mode",
    "restore_bypass_modes",
];

const KNOWN_SANDBOX_POLICY_KEYS: &[&str] = &[
    "allow_git_write",
    "allow_loopback",
    "include_dev_caches",
    "scrub_secrets",
    "extra_writable_paths",
    "allow_read_paths",
    "allow_unix_sockets",
    "pass_env",
    "extra_scrub_env",
    "allowed_domains",
];

const KNOWN_TUI_KEYS: &[&str] = &[
    "fullscreen",
    "mouse_scroll",
    "markdown_line_numbers",
    "show_live_thinking",
    "status_bar",
    "theme",
    "expand",
];

const KNOWN_TUI_EXPAND_KEYS: &[&str] = &[
    "peek_command_lines",
    "peek_output_lines",
    "peek_output_step",
    "peek_output_max_lines",
];

const KNOWN_TUI_STATUS_BAR_KEYS: &[&str] = &[
    "enabled",
    "layout",
    "left",
    "right",
    "second_left",
    "second_right",
    "context_style",
    "context_bar_width",
    "context_show_tokens",
    "effort_style",
    "tokens_style",
];

const KNOWN_TUI_THEME_KEYS: &[&str] = &[
    "preset", "accent", "brand", "success", "warn", "error", "dim",
];

const KNOWN_CUSTOM_MODEL_KEYS: &[&str] = &[
    "provider",
    "protocol",
    "base_url",
    "api_key_env",
    "context_window",
    "max_output_tokens",
    "supports_thinking",
    "supports_temperature",
    "preserve_reasoning_content",
    "max_compaction_trigger_tokens",
    "extra_headers",
    "api_version",
    "ca_cert_path",
    "proxy_url",
    "connect_timeout_secs",
    "idle_timeout_secs",
    "request_timeout_secs",
];

const KNOWN_POLICY_RULE_KEYS: &[&str] = &[
    "id",
    "tool_pattern",
    "capability",
    "action",
    "hard_deny",
    "reason",
];

fn typo_hint(full_key: &str) -> Option<&'static str> {
    match full_key {
        "max_turns" => Some("max_turn_steps"),
        "mode" | "permission_mode" => Some("policy_mode"),
        "thinking" | "reasoning_effort" => Some("effort"),
        "headers" => Some("extra_headers"),
        "proxy" => Some("proxy_url"),
        "ca_cert" => Some("ca_cert_path"),
        "tui.thinking" | "tui.live_thinking" => Some("tui.show_live_thinking"),
        _ => None,
    }
}

fn check_table_keys(
    table: &toml::map::Map<String, toml::Value>,
    section_prefix: &str,
    known: &[&str],
    source_label: &str,
    warnings: &mut Vec<String>,
) {
    for key in table.keys() {
        if !known.contains(&key.as_str()) {
            let full = if section_prefix.is_empty() {
                key.clone()
            } else {
                format!("{section_prefix}.{key}")
            };
            let hint = typo_hint(&full)
                .map(|s| format!(" (did you mean '{s}'?)"))
                .unwrap_or_default();
            warnings.push(format!(
                "unknown config key '{full}' in {source_label}{hint}"
            ));
        }
    }
}

/// 检查 TOML 配置文本中的未知顶层及嵌套节键名，帮助捕获 `max_turns` 等拼写错误。
pub fn detect_unknown_config_keys(raw: &str, source_label: &str) -> Vec<String> {
    let Ok(toml::Value::Table(root)) = raw.parse::<toml::Value>() else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    check_table_keys(&root, "", KNOWN_TOP_LEVEL_KEYS, source_label, &mut warnings);

    if let Some(toml::Value::Table(sbx)) = root.get("sandbox_policy") {
        check_table_keys(
            sbx,
            "sandbox_policy",
            KNOWN_SANDBOX_POLICY_KEYS,
            source_label,
            &mut warnings,
        );
    }

    if let Some(toml::Value::Table(resume)) = root.get("resume") {
        check_table_keys(
            resume,
            "resume",
            KNOWN_RESUME_KEYS,
            source_label,
            &mut warnings,
        );
    }

    if let Some(toml::Value::Table(tui)) = root.get("tui") {
        check_table_keys(tui, "tui", KNOWN_TUI_KEYS, source_label, &mut warnings);
        if let Some(toml::Value::Table(sb)) = tui.get("status_bar") {
            check_table_keys(
                sb,
                "tui.status_bar",
                KNOWN_TUI_STATUS_BAR_KEYS,
                source_label,
                &mut warnings,
            );
        }
        if let Some(toml::Value::Table(theme)) = tui.get("theme") {
            check_table_keys(
                theme,
                "tui.theme",
                KNOWN_TUI_THEME_KEYS,
                source_label,
                &mut warnings,
            );
        }
        if let Some(toml::Value::Table(expand)) = tui.get("expand") {
            check_table_keys(
                expand,
                "tui.expand",
                KNOWN_TUI_EXPAND_KEYS,
                source_label,
                &mut warnings,
            );
        }
    }

    if let Some(toml::Value::Table(models)) = root.get("models") {
        for (model_id, val) in models {
            if let toml::Value::Table(model_tbl) = val {
                check_table_keys(
                    model_tbl,
                    &format!("models.{model_id}"),
                    KNOWN_CUSTOM_MODEL_KEYS,
                    source_label,
                    &mut warnings,
                );
            }
        }
    }

    if let Some(toml::Value::Array(rules)) = root.get("policy_rules") {
        for (idx, item) in rules.iter().enumerate() {
            if let toml::Value::Table(rule_tbl) = item {
                check_table_keys(
                    rule_tbl,
                    &format!("policy_rules[{idx}]"),
                    KNOWN_POLICY_RULE_KEYS,
                    source_label,
                    &mut warnings,
                );
            }
        }
    }

    warnings
}
