//! Shell 前缀白名单、危险命令识别与开发参数校验策略（[`ShellPrefixPolicy`]）。

use medal_protocol::CapabilityKind;
use serde_json::Value;

use super::glob::glob_match;
use super::scoped_approval::is_safe_scope_word;
use super::shell_lexer::{
    ParsedShellCommand, tokenize_shell_command, tokenize_shell_command_depth,
};
use super::{Policy, PolicyContext, PolicyVerdict};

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

    /// 常见本地研发安全预设：硬拦截毁灭性命令，自动放行只读 Git 查询与常规 Cargo 检查测试命令。
    pub fn safe_dev_defaults() -> Self {
        Self {
            hard_deny_patterns: vec![
                "*rm -rf /*".to_owned(),
                "*rm -fr /*".to_owned(),
                "*rm -r -f /*".to_owned(),
                "*rm -f -r /*".to_owned(),
                "*rm -rf ~*".to_owned(),
                "*rm -fr ~*".to_owned(),
                "*rm -r -f ~*".to_owned(),
                "*rm -f -r ~*".to_owned(),
                "*mkfs.*".to_owned(),
            ],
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

        for pattern in &self.hard_deny_patterns {
            if glob_match(pattern, cmd) || glob_match(pattern, &normalized_cmd) {
                return PolicyVerdict::HardDeny {
                    reason: format!("command matches hard-deny pattern '{pattern}'"),
                };
            }
        }

        let parsed = tokenize_shell_command(raw_cmd);
        if let Some(reason) = detect_destructive_shell_command(&parsed) {
            return PolicyVerdict::HardDeny { reason };
        }

        for pattern in &self.deny_patterns {
            if glob_match(pattern, cmd) || glob_match(pattern, &normalized_cmd) {
                return PolicyVerdict::Deny {
                    reason: format!("command matches deny pattern '{pattern}'"),
                };
            }
        }

        // 显式请求联网执行时绝不因安全命令前缀而跳过网络审批
        if ctx.input.get("allow_network").and_then(Value::as_bool) == Some(true) {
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

pub(super) const MAX_SHELL_EVAL_DEPTH: u8 = 4;

/// 为需要人工确认的 Shell 类工具建议一个安全的会话级作用域前缀（如 `"cargo test *"`）。
///
/// 安全契约（默认拒绝 + 显式安全工具白名单）：
pub(super) fn detect_destructive_shell_command(parsed: &ParsedShellCommand) -> Option<String> {
    detect_destructive_shell_command_depth(parsed, 0)
}

fn detect_destructive_shell_command_depth(
    parsed: &ParsedShellCommand,
    depth: u8,
) -> Option<String> {
    for segment in &parsed.segments {
        if let Some(reason) = detect_destructive_segment(&segment.words, depth) {
            return Some(reason);
        }
    }
    None
}

#[allow(clippy::too_many_lines)]
fn detect_destructive_segment(words: &[String], depth: u8) -> Option<String> {
    let mut idx = 0usize;
    // 剥离前置 `KEY=VALUE` 环境变量赋值、Shell 控制关键字与常见执行包装器
    while idx < words.len() {
        let w = words[idx].as_str();
        if is_env_assignment(w) {
            idx += 1;
            continue;
        }
        let base = w.rsplit('/').next().unwrap_or(w);
        if matches!(
            base,
            "if" | "then"
                | "elif"
                | "else"
                | "do"
                | "while"
                | "until"
                | "!"
                | "builtin"
                | "nohup"
                | "setsid"
        ) {
            idx += 1;
            continue;
        }
        if base == "time" {
            idx += 1;
            while idx < words.len() && words[idx] == "-p" {
                idx += 1;
            }
            continue;
        }
        if base == "command" {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let is_end = words[idx] == "--";
                idx += 1;
                if is_end {
                    break;
                }
            }
            continue;
        }
        if base == "exec" {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let flag = words[idx].as_str();
                idx += 1;
                if flag == "--" {
                    break;
                }
                if flag == "-a" && idx < words.len() {
                    idx += 1;
                }
            }
            continue;
        }
        if base == "env" {
            idx += 1;
            while idx < words.len() {
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if matches!(arg, "-S" | "--split-string") {
                    idx += 1;
                    if let Some(script) = words.get(idx) {
                        if depth < MAX_SHELL_EVAL_DEPTH {
                            let sub = tokenize_shell_command_depth(script, depth + 1);
                            if let Some(reason) =
                                detect_destructive_shell_command_depth(&sub, depth + 1)
                            {
                                return Some(reason);
                            }
                        }
                        idx += 1;
                    }
                    continue;
                }
                if matches!(arg, "-u" | "--unset" | "-C" | "--chdir" | "-P" | "-a") {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with('-') || is_env_assignment(arg) {
                    idx += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if matches!(base, "sudo" | "doas") {
            idx += 1;
            while idx < words.len() {
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if matches!(
                    arg,
                    "-u" | "--user"
                        | "-g"
                        | "--group"
                        | "-C"
                        | "--close-from"
                        | "-D"
                        | "--chdir"
                        | "-h"
                        | "--host"
                        | "-p"
                        | "--prompt"
                        | "-R"
                        | "--chroot"
                        | "-T"
                        | "--command-timeout"
                        | "-r"
                        | "--role"
                        | "-t"
                        | "--type"
                        | "-a"
                        | "-c"
                ) {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with('-') || is_env_assignment(arg) {
                    idx += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if matches!(base, "nice" | "ionice" | "stdbuf") {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let arg = words[idx].as_str();
                idx += 1;
                if arg == "--" {
                    break;
                }
                let takes_val = match base {
                    "nice" => matches!(arg, "-n" | "--adjustment"),
                    "ionice" => matches!(
                        arg,
                        "-c" | "--class" | "-n" | "--classdata" | "-p" | "-P" | "-u"
                    ),
                    "stdbuf" => {
                        matches!(arg, "-i" | "--input" | "-o" | "--output" | "-e" | "--error")
                    }
                    _ => false,
                };
                if takes_val && idx < words.len() {
                    idx += 1;
                }
            }
            continue;
        }
        if base == "timeout" {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let arg = words[idx].as_str();
                idx += 1;
                if arg == "--" {
                    break;
                }
                if matches!(arg, "-k" | "--kill-after" | "-s" | "--signal") && idx < words.len() {
                    idx += 1;
                }
            }
            // 跳过 timeout 的时长位置参数
            if idx < words.len() {
                idx += 1;
            }
            continue;
        }
        break;
    }

    let cmd = words.get(idx)?.as_str();
    let base = cmd.rsplit('/').next().unwrap_or(cmd);

    // 递归检查 `eval <args>` 与 `sh`/`bash`/`zsh`/`dash`/`ksh -c <script>` 内部载荷
    if depth < MAX_SHELL_EVAL_DEPTH {
        if base == "eval" && idx + 1 < words.len() {
            let joined = words[idx + 1..].join(" ");
            let sub = tokenize_shell_command_depth(&joined, depth + 1);
            if let Some(reason) = detect_destructive_shell_command_depth(&sub, depth + 1) {
                return Some(reason);
            }
        } else if matches!(base, "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash")
            && let Some(script) = extract_shell_c_script(&words[idx + 1..])
        {
            let sub = tokenize_shell_command_depth(script, depth + 1);
            if let Some(reason) = detect_destructive_shell_command_depth(&sub, depth + 1) {
                return Some(reason);
            }
        }
    }

    if base == "mkfs" || base.starts_with("mkfs.") {
        return Some(format!(
            "destructive filesystem command '{base}' is blocked"
        ));
    }
    if base != "rm" {
        return None;
    }

    let mut recursive = false;
    let mut force = false;
    let mut end_of_flags = false;
    let mut targets = Vec::new();
    for arg in &words[idx + 1..] {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && arg.starts_with("--") {
            match arg.as_str() {
                "--recursive" => recursive = true,
                "--force" | "--interactive=never" | "--interactive=no" | "--interactive=none" => {
                    force = true;
                }
                _ => {}
            }
            continue;
        }
        if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
            for ch in arg[1..].chars() {
                match ch {
                    'r' | 'R' => recursive = true,
                    'f' => force = true,
                    _ => {}
                }
            }
            continue;
        }
        targets.push(arg.as_str());
    }

    if recursive
        && force
        && targets
            .iter()
            .any(|target| is_root_or_home_rm_target(target))
    {
        return Some(
            "destructive recursive forced removal of root/home path is blocked".to_owned(),
        );
    }
    None
}

fn extract_shell_c_script(args: &[String]) -> Option<&str> {
    let mut saw_c = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        if arg == "-o" || arg == "+o" {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            if arg == "-c" || (!arg.starts_with("--") && arg[1..].contains('c')) {
                saw_c = true;
            }
            i += 1;
            continue;
        }
        break;
    }
    saw_c.then(|| args.get(i).map(String::as_str)).flatten()
}

pub(super) fn is_env_assignment(word: &str) -> bool {
    let Some((key, _)) = word.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_root_or_home_rm_target(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }

    for home_prefix in ["~", "$HOME", "${HOME}"] {
        if trimmed == home_prefix {
            return true;
        }
        if let Some(rest) = trimmed.strip_prefix(home_prefix)
            && rest.starts_with('/')
        {
            let mut stack: Vec<&str> = Vec::new();
            let mut escaped_above = false;
            for seg in rest.split('/') {
                match seg {
                    "" | "." => {}
                    ".." => {
                        if stack.pop().is_none() {
                            escaped_above = true;
                        }
                    }
                    other => stack.push(other),
                }
            }
            return escaped_above || stack.is_empty() || stack.as_slice() == ["*"];
        }
    }

    if trimmed.starts_with('/') {
        let mut stack: Vec<&str> = Vec::new();
        for seg in trimmed.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    let _ = stack.pop();
                }
                other => stack.push(other),
            }
        }
        return stack.is_empty() || stack.as_slice() == ["*"];
    }

    false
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

fn is_safe_git_ref_or_path(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with('/')
        && !arg.starts_with('~')
        && !contains_parent_path_traversal(arg)
        && !arg.contains(":/")
        && !arg.contains(":..")
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b'/' | b':' | b'~' | b'^' | b'@' | b'+'
                )
        })
}

fn is_safe_cargo_filter(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with('/')
        && !contains_parent_path_traversal(arg)
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'))
}

fn is_safe_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn allowed_dev_arguments(words: &[String]) -> bool {
    let program = words.first().and_then(|word| word.rsplit('/').next());
    let subcommand = words.get(1).map(String::as_str);
    let rest = words.get(2..).unwrap_or(&[]);

    match (program, subcommand) {
        (Some("git"), Some("status")) => rest.iter().all(|arg| {
            matches!(
                arg.as_str(),
                "-s" | "--short" | "-b" | "--branch" | "--porcelain" | "-sb" | "--ignored"
            )
        }),
        (Some("git"), Some("diff")) => rest.iter().all(|arg| {
            matches!(
                arg.as_str(),
                "--cached"
                    | "--staged"
                    | "--stat"
                    | "--name-only"
                    | "--name-status"
                    | "--check"
                    | "--no-color"
                    | "--no-ext-diff"
                    | "--"
            ) || is_safe_git_ref_or_path(arg)
        }),
        (Some("git"), Some("log")) => {
            let mut iter = rest.iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--oneline" | "--decorate" | "--graph" | "--all" | "--stat" | "--no-color"
                    | "--" => {}
                    "-n" => {
                        if iter.next().is_none_or(|n| n.parse::<u32>().is_err()) {
                            return false;
                        }
                    }
                    other
                        if other
                            .strip_prefix('-')
                            .is_some_and(|n| n.parse::<u32>().is_ok())
                            || other
                                .strip_prefix("--max-count=")
                                .is_some_and(|n| n.parse::<u32>().is_ok())
                            || is_safe_git_ref_or_path(other) => {}
                    _ => return false,
                }
            }
            true
        }
        (Some("git"), Some("show")) => rest.iter().all(|arg| {
            matches!(
                arg.as_str(),
                "--stat"
                    | "--name-only"
                    | "--name-status"
                    | "--no-color"
                    | "--oneline"
                    | "--no-patch"
                    | "-s"
                    | "--"
            ) || is_safe_git_ref_or_path(arg)
        }),
        (Some("cargo"), Some(sub @ ("test" | "check" | "clippy"))) => {
            allowed_cargo_dev_arguments(sub, rest)
        }
        // 其他命令只有调用方显式配置的自定义前缀才能到达此处。
        _ => true,
    }
}

fn allowed_cargo_dev_arguments(subcommand: &str, rest: &[String]) -> bool {
    let mut iter = rest.iter();
    let mut after_double_dash = false;
    while let Some(arg) = iter.next() {
        if after_double_dash {
            let ok = match subcommand {
                "test" => {
                    matches!(
                        arg.as_str(),
                        "--nocapture"
                            | "--exact"
                            | "--ignored"
                            | "--include-ignored"
                            | "--show-output"
                            | "--list"
                            | "--quiet"
                            | "-q"
                    ) || arg
                        .strip_prefix("--test-threads=")
                        .is_some_and(|n| n.parse::<u32>().is_ok())
                        || matches!(
                            arg.as_str(),
                            "--color=never" | "--color=auto" | "--color=always"
                        )
                        || (arg == "--test-threads"
                            && iter.next().is_some_and(|n| n.parse::<u32>().is_ok()))
                        || is_safe_cargo_filter(arg)
                }
                "clippy" => {
                    matches!(arg.as_str(), "-D" | "-W" | "-A" | "-F")
                        && iter.next().is_some_and(|lint| is_safe_scope_word(lint))
                }
                _ => false,
            };
            if !ok {
                return false;
            }
            continue;
        }

        match arg.as_str() {
            "--" => after_double_dash = true,
            "--workspace"
            | "--all"
            | "--all-targets"
            | "--all-features"
            | "--no-default-features"
            | "--lib"
            | "--tests"
            | "--bins"
            | "--examples"
            | "--doc"
            | "--release"
            | "--locked"
            | "--offline"
            | "--frozen"
            | "--quiet"
            | "-q"
            | "--no-run"
            | "--no-fail-fast" => {}
            "-p" | "--package" | "--test" | "--bin" | "--example" => {
                if iter.next().is_none_or(|name| !is_safe_package_name(name)) {
                    return false;
                }
            }
            other if subcommand == "test" && is_safe_cargo_filter(other) => {}
            _ => return false,
        }
    }
    true
}

fn matches_command_prefix(cmd: &str, prefix: &str) -> bool {
    if cmd == prefix {
        return true;
    }
    cmd.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}
