//! Shell 前缀白名单、危险命令识别与开发参数校验策略（[`ShellPrefixPolicy`]）。

use medal_protocol::CapabilityKind;
use serde_json::Value;

use super::glob::glob_match;
use super::shell_lexer::tokenize_shell_command;
use super::{Policy, PolicyContext, PolicyVerdict};

mod allowlist;
mod destructive;

use allowlist::{allowed_dev_arguments, matches_command_prefix};
pub(super) use destructive::detect_destructive_shell_command;

pub(super) const MAX_SHELL_EVAL_DEPTH: u8 = 16;

/// Shell 命令前缀与危险模式策略：根据 `input["command"]` 精准放行安全命令或拦截高危指令。
#[derive(Debug, Clone)]
pub struct ShellPrefixPolicy {
    hard_deny_patterns: Vec<String>,
    deny_patterns: Vec<String>,
    allow_prefixes: Vec<String>,
}

impl ShellPrefixPolicy {
    /// 构造自定义 Shell 策略。
    pub const fn new(
        hard_deny_patterns: Vec<String>,
        deny_patterns: Vec<String>,
        allow_prefixes: Vec<String>,
    ) -> Self {
        Self {
            hard_deny_patterns,
            deny_patterns,
            allow_prefixes,
        }
    }

    /// 常见本地研发安全预设：基于词法与命令语义硬拦截毁灭性命令，自动放行只读 Git 查询与常规 Cargo 检查测试命令。
    pub fn safe_dev_defaults() -> Self {
        Self {
            // 不再使用原始字符串子串硬拦截，避免误杀 `git commit -m "rm -rf /"` 或 `rg "mkfs."`；
            // 所有破坏性检测统一由词法解析后的 `detect_destructive_shell_command` 在命令位执行。
            hard_deny_patterns: Vec::new(),
            deny_patterns: Vec::new(),
            allow_prefixes: vec![
                "cargo test".to_owned(),
                "cargo check".to_owned(),
                "cargo clippy".to_owned(),
                "git status".to_owned(),
                "git diff".to_owned(),
                "git log".to_owned(),
                "git show".to_owned(),
            ],
        }
    }
}

impl Policy for ShellPrefixPolicy {
    fn name(&self) -> &'static str {
        "shell-prefix"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        if ctx.spec.capability != CapabilityKind::ProcessExec {
            return PolicyVerdict::Abstain;
        }
        let Some(raw_cmd) = ctx.input.get("command").and_then(Value::as_str) else {
            return PolicyVerdict::Abstain;
        };
        let cmd = raw_cmd.trim();
        let normalized_cmd = collapse_whitespace(cmd);

        let parsed = tokenize_shell_command(raw_cmd);
        if let Some(reason) = detect_destructive_shell_command(&parsed) {
            return PolicyVerdict::HardDeny { reason };
        }

        for pattern in &self.hard_deny_patterns {
            for segment in &parsed.segments {
                let seg_cmd = segment.words.join(" ");
                if glob_match(pattern, &seg_cmd) {
                    return PolicyVerdict::HardDeny {
                        reason: format!("command matches hard-deny pattern '{pattern}'"),
                    };
                }
            }
        }

        for pattern in &self.deny_patterns {
            if glob_match(pattern, cmd) || glob_match(pattern, &normalized_cmd) {
                return PolicyVerdict::Deny {
                    reason: format!("command matches deny pattern '{pattern}'"),
                };
            }
        }

        // 显式请求联网、放宽细粒度沙箱边界或绕过 OS 沙箱时绝不因安全命令前缀而跳过人工审批
        if ctx.input.get("allow_network").and_then(Value::as_bool) == Some(true)
            || ctx.input.get("bypass_sandbox").and_then(Value::as_bool) == Some(true)
            || super::has_sandbox_overrides(ctx.input)
        {
            return PolicyVerdict::Abstain;
        }

        // 仅接受单一简单命令且不含引号、元字符、重定向、变量展开、注释、通配符或非 ASCII 空白的字面量词。
        if parsed.is_simple_unquoted_literal()
            && self
                .allow_prefixes
                .iter()
                .any(|prefix| matches_command_prefix(&normalized_cmd, prefix))
            && allowed_dev_arguments(&parsed.segments[0].words)
        {
            // cargo 命令会执行项目内 build.rs / proc-macro / 测试二进制，
            // 未启用 OS 沙箱时绝不自动放行，必须交由人工确认。
            let is_cargo = parsed.segments[0]
                .words
                .first()
                .and_then(|w| w.rsplit('/').next())
                == Some("cargo");
            if is_cargo && !ctx.sandbox_enabled {
                return PolicyVerdict::Abstain;
            }
            return PolicyVerdict::Allow;
        }

        PolicyVerdict::Abstain
    }
}

pub(super) fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

pub(super) fn is_env_assignment(word: &str) -> bool {
    let Some((key, _)) = word.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) fn contains_parent_path_traversal(arg: &str) -> bool {
    arg == ".."
        || arg.starts_with("../")
        || arg.ends_with("/..")
        || arg.contains("/../")
        || arg.starts_with("..\\")
        || arg.ends_with("\\..")
        || arg.contains("\\..\\")
}
