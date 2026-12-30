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

pub(super) const MAX_SHELL_EVAL_DEPTH: u8 = 16;
const SHELL_DEPTH_EXCEEDED_REASON: &str =
    "shell command nesting depth limit exceeded; blocked for safety";

pub(super) fn detect_destructive_shell_command(parsed: &ParsedShellCommand) -> Option<String> {
    detect_destructive_shell_command_depth(parsed, 0)
}

fn detect_destructive_shell_command_depth(
    parsed: &ParsedShellCommand,
    depth: u8,
) -> Option<String> {
    if parsed.depth_exceeded || depth > MAX_SHELL_EVAL_DEPTH {
        return Some(SHELL_DEPTH_EXCEEDED_REASON.to_owned());
    }
    let mut saw_root_or_home_producer = false;
    for segment in &parsed.segments {
        if let Some(reason) = detect_destructive_segment(
            &segment.words,
            &segment.stdin_payloads,
            depth,
            saw_root_or_home_producer,
        ) {
            return Some(reason);
        }
        if is_root_or_home_producer(&segment.words) {
            saw_root_or_home_producer = true;
        }
    }
    None
}

fn eval_nested_shell_script(script: &str, depth: u8) -> Option<String> {
    if depth >= MAX_SHELL_EVAL_DEPTH {
        return Some(SHELL_DEPTH_EXCEEDED_REASON.to_owned());
    }
    let sub = tokenize_shell_command_depth(script, depth + 1);
    detect_destructive_shell_command_depth(&sub, depth + 1)
}

/// 逐字符解析短选项簇（如 `-nu`、`-vk`、`-ca`）：若某短标志需要参数，消费当前词剩余部分或下一个词。
fn advance_short_flag_cluster(
    words: &[String],
    idx: usize,
    takes_arg: impl Fn(char) -> bool,
) -> usize {
    let arg = words[idx].as_str();
    for (byte_pos, ch) in arg[1..].char_indices() {
        if takes_arg(ch) {
            let rest = &arg[1 + byte_pos + ch.len_utf8()..];
            return if rest.is_empty() {
                (idx + 2).min(words.len())
            } else {
                idx + 1
            };
        }
    }
    idx + 1
}

fn is_root_or_home_producer(words: &[String]) -> bool {
    let idx = skip_command_wrappers(words, 0, &mut None);
    let Some(cmd) = words.get(idx) else {
        return false;
    };
    let base = cmd.rsplit('/').next().unwrap_or(cmd.as_str());
    match base {
        "find" => extract_find_roots(&words[idx + 1..])
            .iter()
            .any(|root| is_root_or_home_rm_target(root)),
        "echo" | "printf" | "ls" => words[idx + 1..]
            .iter()
            .any(|arg| is_root_or_home_rm_target(arg)),
        _ => false,
    }
}

#[allow(clippy::too_many_lines)]
fn skip_command_wrappers(words: &[String], depth: u8, nested_reason: &mut Option<String>) -> usize {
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
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if arg.starts_with("--") || arg.len() == 1 {
                    idx += 1;
                    continue;
                }
                idx = advance_short_flag_cluster(words, idx, |c| c == 'a');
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
                if let Some(script) = arg.strip_prefix("--split-string=") {
                    if nested_reason.is_none()
                        && let Some(reason) = eval_nested_shell_script(script, depth)
                    {
                        *nested_reason = Some(reason);
                    }
                    idx += 1;
                    continue;
                }
                if arg == "--split-string" {
                    if let Some(script) = words.get(idx + 1)
                        && nested_reason.is_none()
                        && let Some(reason) = eval_nested_shell_script(script, depth)
                    {
                        *nested_reason = Some(reason);
                    }
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if matches!(arg, "--unset" | "--chdir" | "--argv0") {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with("--") || arg == "-" || is_env_assignment(arg) {
                    idx += 1;
                    continue;
                }
                if arg.starts_with('-') && arg.len() > 1 {
                    let mut consumed = false;
                    for (byte_pos, ch) in arg[1..].char_indices() {
                        let rest = &arg[1 + byte_pos + ch.len_utf8()..];
                        if ch == 'S' {
                            let script = if rest.is_empty() {
                                let s = words.get(idx + 1).map(String::as_str);
                                idx = (idx + 2).min(words.len());
                                s
                            } else {
                                idx += 1;
                                Some(rest)
                            };
                            if let Some(script) = script
                                && nested_reason.is_none()
                                && let Some(reason) = eval_nested_shell_script(script, depth)
                            {
                                *nested_reason = Some(reason);
                            }
                            consumed = true;
                            break;
                        }
                        if matches!(ch, 'u' | 'C' | 'P' | 'a') {
                            idx = if rest.is_empty() {
                                (idx + 2).min(words.len())
                            } else {
                                idx + 1
                            };
                            consumed = true;
                            break;
                        }
                    }
                    if !consumed {
                        idx += 1;
                    }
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
                    "--user"
                        | "--group"
                        | "--close-from"
                        | "--chdir"
                        | "--host"
                        | "--prompt"
                        | "--chroot"
                        | "--command-timeout"
                        | "--role"
                        | "--type"
                        | "--other-user"
                ) {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with("--") || arg == "-" || is_env_assignment(arg) {
                    idx += 1;
                    continue;
                }
                if arg.starts_with('-') && arg.len() > 1 {
                    idx = advance_short_flag_cluster(words, idx, |c| {
                        matches!(
                            c,
                            'u' | 'g'
                                | 'C'
                                | 'D'
                                | 'h'
                                | 'p'
                                | 'R'
                                | 'T'
                                | 'r'
                                | 't'
                                | 'a'
                                | 'c'
                                | 'U'
                        )
                    });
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
                if arg == "--" {
                    idx += 1;
                    break;
                }
                let long_takes_val = match base {
                    "nice" => arg == "--adjustment",
                    "ionice" => matches!(arg, "--class" | "--classdata"),
                    "stdbuf" => matches!(arg, "--input" | "--output" | "--error"),
                    _ => false,
                };
                if long_takes_val {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with("--") || arg.len() == 1 {
                    idx += 1;
                    continue;
                }
                idx = advance_short_flag_cluster(words, idx, |c| match base {
                    "nice" => c == 'n',
                    "ionice" => matches!(c, 'c' | 'n' | 'p' | 'P' | 'u'),
                    "stdbuf" => matches!(c, 'i' | 'o' | 'e'),
                    _ => false,
                });
            }
            continue;
        }
        if base == "timeout" {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                let arg = words[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if matches!(arg, "--kill-after" | "--signal") {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if arg.starts_with("--") || arg.len() == 1 {
                    idx += 1;
                    continue;
                }
                idx = advance_short_flag_cluster(words, idx, |c| matches!(c, 'k' | 's'));
            }
            // 跳过 timeout 的时长位置参数
            if idx < words.len() {
                idx += 1;
            }
            continue;
        }
        break;
    }
    idx
}

#[allow(clippy::too_many_lines)]
fn detect_destructive_segment(
    words: &[String],
    stdin_payloads: &[String],
    depth: u8,
    saw_root_or_home_producer: bool,
) -> Option<String> {
    let mut nested_reason = None;
    let idx = skip_command_wrappers(words, depth, &mut nested_reason);
    if nested_reason.is_some() {
        return nested_reason;
    }

    let cmd = words.get(idx)?.as_str();
    let base = cmd.rsplit('/').next().unwrap_or(cmd);
    let args = &words[idx + 1..];

    // 递归检查 `eval <args>`、`sh`/`bash`/`zsh`/`dash`/`ksh`/`ash -c <script>` 以及无 `-c` 时的 stdin 载荷
    if base == "eval" && !args.is_empty() {
        let joined = args.join(" ");
        if let Some(reason) = eval_nested_shell_script(&joined, depth) {
            return Some(reason);
        }
    } else if matches!(base, "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash") {
        if let Some(script) = extract_shell_c_script(args) {
            if let Some(reason) = eval_nested_shell_script(script, depth) {
                return Some(reason);
            }
        } else {
            for payload in stdin_payloads {
                if let Some(reason) = eval_nested_shell_script(payload, depth) {
                    return Some(reason);
                }
            }
        }
    }

    if base == "mkfs" || base.starts_with("mkfs.") {
        return Some(format!(
            "destructive filesystem command '{base}' is blocked"
        ));
    }

    if base == "dd" {
        if let Some(device) = detect_destructive_dd_target(args) {
            return Some(format!(
                "destructive raw device write 'dd of={device}' is blocked"
            ));
        }
        return None;
    }

    if base == "find" {
        return detect_destructive_find(args, depth);
    }

    if base == "xargs" {
        return detect_destructive_xargs(args, depth, saw_root_or_home_producer);
    }

    if base == "chmod" {
        return detect_destructive_chmod(args);
    }

    if base == "rm" {
        return detect_destructive_rm(args);
    }

    None
}

fn detect_destructive_rm(args: &[String]) -> Option<String> {
    let (recursive, targets) = parse_rm_flags_and_targets(args);
    if recursive
        && targets
            .iter()
            .any(|target| is_root_or_home_rm_target(target))
    {
        return Some("destructive recursive removal of root/home path is blocked".to_owned());
    }
    None
}

fn parse_rm_flags_and_targets(args: &[String]) -> (bool, Vec<&str>) {
    let mut recursive = false;
    let mut end_of_flags = false;
    let mut targets = Vec::new();
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && arg.starts_with("--") {
            if arg == "--recursive" {
                recursive = true;
            }
            continue;
        }
        if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
            if arg[1..].chars().any(|ch| matches!(ch, 'r' | 'R')) {
                recursive = true;
            }
            continue;
        }
        targets.push(arg.as_str());
    }
    (recursive, targets)
}

fn normalize_absolute_lexical_path(raw: &str) -> Option<String> {
    if !raw.starts_with('/') {
        return None;
    }
    let mut stack: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        Some("/".to_owned())
    } else {
        Some(format!("/{}", stack.join("/")))
    }
}

fn detect_destructive_dd_target(args: &[String]) -> Option<&str> {
    for arg in args {
        if let Some(target) = arg.strip_prefix("of=")
            && let Some(normalized) = normalize_absolute_lexical_path(target)
            && normalized.starts_with("/dev/")
            && !matches!(
                normalized.as_str(),
                "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/tty"
            )
            && !normalized.starts_with("/dev/fd/")
        {
            return Some(target);
        }
    }
    None
}

fn extract_find_roots(args: &[String]) -> Vec<&str> {
    let mut roots = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-H" | "-L" | "-P") || arg.starts_with("-O") {
            i += 1;
            continue;
        }
        if arg == "-D" {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg == "--" {
            i += 1;
            while i < args.len()
                && !args[i].starts_with('-')
                && !matches!(args[i].as_str(), "!" | "(" | ",")
            {
                roots.push(args[i].as_str());
                i += 1;
            }
            break;
        }
        if arg.starts_with('-') || matches!(arg, "!" | "(" | ",") {
            break;
        }
        roots.push(arg);
        i += 1;
    }
    roots
}

fn detect_destructive_find(args: &[String], depth: u8) -> Option<String> {
    let roots = extract_find_roots(args);
    let targets_root_or_home = roots.iter().any(|r| is_root_or_home_rm_target(r));

    if targets_root_or_home && args.iter().any(|a| a == "-delete") {
        return Some("destructive 'find -delete' on root/home path is blocked".to_owned());
    }

    let mut i = 0usize;
    while i < args.len() {
        if matches!(args[i].as_str(), "-exec" | "-execdir") {
            let start = i + 1;
            let mut end = start;
            while end < args.len() && !matches!(args[end].as_str(), ";" | "+") {
                end += 1;
            }
            if start < end {
                let sub_words = &args[start..end];
                if depth >= MAX_SHELL_EVAL_DEPTH {
                    return Some(SHELL_DEPTH_EXCEEDED_REASON.to_owned());
                }
                if let Some(reason) =
                    detect_destructive_segment(sub_words, &[], depth + 1, targets_root_or_home)
                {
                    return Some(reason);
                }
                if targets_root_or_home {
                    let sub_idx = skip_command_wrappers(sub_words, depth, &mut None);
                    if let Some(sub_cmd) = sub_words.get(sub_idx)
                        && sub_cmd.rsplit('/').next() == Some("rm")
                    {
                        return Some(
                            "destructive 'find -exec rm' on root/home path is blocked".to_owned(),
                        );
                    }
                }
            }
            i = end + 1;
            continue;
        }
        i += 1;
    }

    None
}

#[allow(clippy::too_many_lines)]
fn detect_destructive_xargs(
    args: &[String],
    depth: u8,
    saw_root_or_home_producer: bool,
) -> Option<String> {
    let mut i = 0usize;
    let mut repl_str: Option<&str> = None;

    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        if arg == "--replace" {
            repl_str = Some("{}");
            i += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--replace=") {
            repl_str = Some(if val.is_empty() { "{}" } else { val });
            i += 1;
            continue;
        }
        if matches!(
            arg,
            "--arg-file"
                | "--delimiter"
                | "--eof"
                | "--max-lines"
                | "--max-args"
                | "--max-procs"
                | "--max-chars"
                | "--process-slot-var"
        ) {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let mut consumed = false;
            for (byte_pos, ch) in arg[1..].char_indices() {
                let rest = &arg[1 + byte_pos + ch.len_utf8()..];
                if matches!(ch, 'I' | 'J') {
                    if rest.is_empty() {
                        repl_str = args.get(i + 1).map(String::as_str);
                        i = (i + 2).min(args.len());
                    } else {
                        repl_str = Some(rest);
                        i += 1;
                    }
                    consumed = true;
                    break;
                }
                if ch == 'i' {
                    repl_str = Some(if rest.is_empty() { "{}" } else { rest });
                    i += 1;
                    consumed = true;
                    break;
                }
                if matches!(ch, 'a' | 'd' | 'E' | 'L' | 'n' | 'P' | 's' | 'S') {
                    i = if rest.is_empty() {
                        (i + 2).min(args.len())
                    } else {
                        i + 1
                    };
                    consumed = true;
                    break;
                }
                if ch == 'e' {
                    if !rest.is_empty() {
                        i += 1;
                        consumed = true;
                        break;
                    }
                } else if ch == 'l' {
                    if !rest.is_empty() {
                        i += 1;
                        consumed = true;
                        break;
                    }
                    if args.get(i + 1).is_some_and(|next| {
                        !next.is_empty() && next.bytes().all(|b| b.is_ascii_digit())
                    }) {
                        i = (i + 2).min(args.len());
                        consumed = true;
                        break;
                    }
                }
            }
            if !consumed {
                i += 1;
            }
            continue;
        }
        break;
    }

    let sub_words = &args[i..];
    if sub_words.is_empty() {
        return None;
    }

    if depth >= MAX_SHELL_EVAL_DEPTH {
        return Some(SHELL_DEPTH_EXCEEDED_REASON.to_owned());
    }
    if let Some(reason) =
        detect_destructive_segment(sub_words, &[], depth + 1, saw_root_or_home_producer)
    {
        return Some(reason);
    }

    let sub_idx = skip_command_wrappers(sub_words, depth, &mut None);
    let sub_cmd = sub_words.get(sub_idx)?.as_str();
    let sub_base = sub_cmd.rsplit('/').next().unwrap_or(sub_cmd);
    if sub_base == "rm" {
        let (recursive, targets) = parse_rm_flags_and_targets(&sub_words[sub_idx + 1..]);
        let has_placeholder = targets
            .iter()
            .any(|t| *t == "{}" || repl_str.is_some_and(|r| !r.is_empty() && t.contains(r)));
        let has_root_target = targets.iter().any(|t| is_root_or_home_rm_target(t));
        if saw_root_or_home_producer
            || has_root_target
            || (recursive && (targets.is_empty() || has_placeholder))
        {
            return Some("destructive 'xargs rm' command is blocked".to_owned());
        }
    }

    None
}

fn detect_destructive_chmod(args: &[String]) -> Option<String> {
    let mut recursive = false;
    let mut end_of_flags = false;
    let mut positional = Vec::new();
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && arg.starts_with("--") {
            if arg == "--recursive" {
                recursive = true;
            }
            continue;
        }
        if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
            // 区分 `-R` 递归标志与符号模式 `-rwx` / `-x`
            if arg[1..].contains('R')
                && arg[1..]
                    .chars()
                    .all(|c| matches!(c, 'R' | 'f' | 'v' | 'c' | 'H' | 'L' | 'P'))
            {
                recursive = true;
                continue;
            }
            if arg[1..]
                .chars()
                .all(|c| matches!(c, 'f' | 'v' | 'c' | 'H' | 'L' | 'P'))
            {
                continue;
            }
        }
        positional.push(arg.as_str());
    }

    if !recursive || positional.len() < 2 {
        return None;
    }
    let mode = positional[0];
    let is_lockout_mode = matches!(
        mode,
        "0" | "00" | "000" | "0000" | "a-rwx" | "a=" | "ugo-rwx" | "ugo=" | "-rwx" | "a-rx"
    );
    if is_lockout_mode
        && positional[1..]
            .iter()
            .any(|target| is_root_or_home_rm_target(target))
    {
        return Some(format!(
            "destructive recursive permission lockout 'chmod -R {mode}' on root/home path is blocked"
        ));
    }
    None
}

fn extract_shell_c_script(args: &[String]) -> Option<&str> {
    let mut saw_c = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" || arg == "-" {
            i += 1;
            break;
        }
        if matches!(arg, "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file") {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        if (arg.starts_with('-') || arg.starts_with('+')) && arg.len() > 1 {
            let flags = &arg[1..];
            if arg.starts_with('-') && flags.contains('c') {
                saw_c = true;
            }
            let needs_opt_arg = flags.contains('o') || flags.contains('O');
            i = (i + 1 + usize::from(needs_opt_arg)).min(args.len());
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
