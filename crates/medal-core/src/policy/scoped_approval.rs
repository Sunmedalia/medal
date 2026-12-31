//! 会话级精细作用域审批建议与安全参数校验。

use medal_protocol::{ApprovalDecision, ApprovalOptions, CapabilityKind};
use serde_json::Value;

use super::PolicyContext;
use super::shell_lexer::tokenize_shell_command;
use super::shell_policy::contains_parent_path_traversal;

/// 统一计算单次工具审批的可用审批选项与会话级授权范围。
///
/// - Shell 执行类工具（`shell_exec` / `shell_bg_start`）仅在命中安全作用域白名单时允许细粒度
///   [`ApprovalDecision::ApprovePatternForSession`]；复合/联网/解释器命令禁用会话级放行；
/// - 其他工具默认允许 [`ApprovalDecision::ApproveForSession`]；
/// - `read_only_locked` 为 `true`（如 `--sandbox read-only`）时禁用 `Auto-Edit` 选项。
pub fn compute_approval_options(
    tool_name: &str,
    input: &Value,
    read_only_locked: bool,
) -> ApprovalOptions {
    let is_shell = matches!(tool_name, "shell_exec" | "shell_bg_start");
    let (session_decision, session_scope) = if is_shell {
        match suggest_session_approval_scope(tool_name, input) {
            Some(pattern) => (
                Some(ApprovalDecision::ApprovePatternForSession {
                    pattern: pattern.clone(),
                }),
                Some(pattern),
            ),
            None => (None, None),
        }
    } else {
        (Some(ApprovalDecision::ApproveForSession), None)
    };
    ApprovalOptions {
        session_decision,
        session_scope,
        allow_auto_edit: !read_only_locked,
    }
}

/// - 含联网请求（`allow_network: true`）、管道/链式操作符（`&&`/`||`/`;`/`|`/`&`/换行）、
///   重定向、变量/命令替换、注释、通配符/波浪号展开、未闭合引号、前置环境变量赋值或路径前缀（`./`、`/`）时，
///   一律返回 `None`；
/// - 仅对显式安全开发/测试/格式化命令白名单及其安全子命令、安全参数生成作用域，
///   杜绝 `git config`/`git push`/`cargo --config`/`timeout`/`make`/`tar`/`python`/`bash` 等被一键放行。
pub fn suggest_session_approval_scope(tool_name: &str, input: &Value) -> Option<String> {
    if !matches!(tool_name, "shell_exec" | "shell_bg_start") {
        return None;
    }
    if input.get("allow_network").and_then(Value::as_bool) == Some(true)
        || input.get("bypass_sandbox").and_then(Value::as_bool) == Some(true)
        || super::has_sandbox_overrides(input)
    {
        return None;
    }
    let raw_cmd = input.get("command").and_then(Value::as_str)?.trim();
    if raw_cmd.is_empty() {
        return None;
    }
    let parsed = tokenize_shell_command(raw_cmd);
    if !parsed.is_single_clean_command() {
        return None;
    }
    let words = &parsed.segments[0].words;
    let prog = words.first()?.as_str();
    // 绝不接受含路径分隔符（如 `./pytest`、`/tmp/evil/pytest`）或 `=` 赋值的首词
    if prog.contains('/') || prog.contains('=') || !is_safe_scope_word(prog) {
        return None;
    }

    // `npm run <script>` / `pnpm run <script>` / `yarn run <script>` / `bun run <script>`
    if matches!(prog, "npm" | "pnpm" | "yarn" | "bun")
        && words.get(1).map(String::as_str) == Some("run")
    {
        let script = words.get(2)?.as_str();
        if !is_safe_scope_word(script) || !scoped_arguments_safe(prog, Some("run"), &words[3..]) {
            return None;
        }
        return Some(format!("{prog} run {script} *"));
    }

    // 显式允许的二词子命令工具
    if let Some(sub) = words.get(1).map(String::as_str)
        && is_allowed_two_word_scope(prog, sub)
    {
        if !scoped_arguments_safe(prog, Some(sub), &words[2..]) {
            return None;
        }
        return Some(format!("{prog} {sub} *"));
    }

    // 显式允许的单词研发测试/检查/格式化工具
    if is_allowed_single_word_scope_program(prog) && scoped_arguments_safe(prog, None, &words[1..])
    {
        return Some(format!("{prog} *"));
    }

    None
}

pub(super) fn is_safe_scope_word(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with('-')
        && !word.contains('/')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

fn is_allowed_two_word_scope(prog: &str, sub: &str) -> bool {
    if !is_safe_scope_word(sub) {
        return false;
    }
    match prog {
        "cargo" => matches!(
            sub,
            "test" | "check" | "clippy" | "fmt" | "build" | "doc" | "bench" | "metadata" | "tree"
        ),
        "git" => matches!(
            sub,
            "status"
                | "diff"
                | "log"
                | "show"
                | "branch"
                | "rev-parse"
                | "ls-files"
                | "blame"
                | "grep"
                | "add"
                | "commit"
                | "stash"
                | "fetch"
                | "pull"
                | "switch"
                | "tag"
        ),
        "npm" | "pnpm" | "yarn" | "bun" => matches!(
            sub,
            "test" | "lint" | "fmt" | "format" | "typecheck" | "build" | "check"
        ),
        "go" => matches!(
            sub,
            "test" | "vet" | "build" | "fmt" | "doc" | "list" | "mod"
        ),
        "rustup" => matches!(sub, "show" | "which" | "component" | "target"),
        _ => false,
    }
}

fn is_allowed_single_word_scope_program(prog: &str) -> bool {
    matches!(
        prog,
        "pytest"
            | "vitest"
            | "jest"
            | "mocha"
            | "ava"
            | "rspec"
            | "phpunit"
            | "ruff"
            | "eslint"
            | "prettier"
            | "biome"
            | "tsc"
            | "mypy"
            | "pyright"
            | "flake8"
            | "black"
            | "isort"
            | "rustfmt"
            | "gofmt"
            | "golangci-lint"
            | "shellcheck"
            | "hadolint"
    )
}

pub(super) fn is_valid_session_approval_pattern(pattern: &str) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return false;
    }
    let prefix = pattern.strip_suffix(" *").unwrap_or(pattern).trim();
    if prefix.is_empty() || prefix.contains('*') || prefix.contains('?') || prefix.contains('/') {
        return false;
    }
    let words: Vec<&str> = prefix.split_ascii_whitespace().collect();
    match words.as_slice() {
        [prog] => is_allowed_single_word_scope_program(prog),
        [prog, sub] => is_allowed_two_word_scope(prog, sub),
        [prog, "run", script]
            if matches!(*prog, "npm" | "pnpm" | "yarn" | "bun") && is_safe_scope_word(script) =>
        {
            true
        }
        _ => false,
    }
}

fn scoped_arguments_safe(prog: &str, _subcmd: Option<&str>, rest: &[String]) -> bool {
    for arg in rest {
        // 统一拒绝波浪号展开、绝对路径与父目录穿越参数
        if arg.starts_with('~')
            || arg.starts_with('/')
            || arg.contains("=~/")
            || arg.contains("=/")
            || contains_parent_path_traversal(arg)
        {
            return false;
        }
        if is_dangerous_scoped_arg(prog, arg) {
            return false;
        }
    }
    true
}

fn is_dangerous_scoped_arg(prog: &str, arg: &str) -> bool {
    match prog {
        "cargo" => matches_any_flag(
            arg,
            &[
                "--config",
                "-Z",
                "--manifest-path",
                "--target-dir",
                "--config-path",
            ],
            &["-Z"],
        ),
        "git" => is_dangerous_git_scoped_arg(arg),
        "go" => matches_any_flag(
            arg,
            &["-exec", "-toolexec", "-o", "-modfile", "-overlay"],
            &[],
        ),
        "npm" | "pnpm" | "yarn" | "bun" => matches_any_flag(
            arg,
            &[
                "--script-shell",
                "--userconfig",
                "--globalconfig",
                "--registry",
                "--prefix",
                "-C",
                "--dir",
                "--cwd",
            ],
            &[],
        ),
        "pytest" => matches_any_flag(
            arg,
            &[
                "-c",
                "--config-file",
                "--rootdir",
                "--confcutdir",
                "--basetemp",
                "-o",
                "--override-ini",
                "-p",
            ],
            &[],
        ),
        "eslint" | "prettier" | "ruff" | "mypy" | "pyright" | "tsc" | "biome" => matches_any_flag(
            arg,
            &[
                "-c",
                "--config",
                "--config-file",
                "--plugin",
                "--rulesdir",
                "--resolve-plugins-relative-to",
            ],
            &[],
        ),
        _ => false,
    }
}

fn matches_any_flag(arg: &str, flags: &[&str], short_prefixes: &[&str]) -> bool {
    flags.iter().any(|f| {
        arg == *f
            || arg
                .strip_prefix(f)
                .is_some_and(|rest| rest.starts_with('='))
    }) || short_prefixes.iter().any(|p| arg.starts_with(p))
}

fn is_dangerous_git_scoped_arg(arg: &str) -> bool {
    matches_any_flag(
        arg,
        &[
            "-c",
            "--config-env",
            "--output",
            "--ext-diff",
            "--exec",
            "-x",
            "--git-dir",
            "--work-tree",
            "--upload-pack",
            "--no-verify",
            "-D",
            "-d",
            "--delete",
            "--force",
            "-f",
            "--force-with-lease",
            "--no-index",
            "--textconv",
            "--exec-path",
            "--namespace",
        ],
        &["-c", "-x"],
    ) || arg.contains(":/")
        || arg.contains(":..")
}

pub(super) fn matches_session_approval_pattern(ctx: &PolicyContext<'_>, pattern: &str) -> bool {
    if ctx.spec.capability != CapabilityKind::ProcessExec {
        return false;
    }
    if ctx.input.get("allow_network").and_then(Value::as_bool) == Some(true)
        || ctx.input.get("bypass_sandbox").and_then(Value::as_bool) == Some(true)
        || super::has_sandbox_overrides(ctx.input)
    {
        return false;
    }
    if !is_valid_session_approval_pattern(pattern) {
        return false;
    }
    let Some(raw_cmd) = ctx.input.get("command").and_then(Value::as_str) else {
        return false;
    };
    let parsed = tokenize_shell_command(raw_cmd.trim());
    if !parsed.is_single_clean_command() {
        return false;
    }
    let words = &parsed.segments[0].words;
    let Some(first) = words.first() else {
        return false;
    };
    if first.contains('/') || first.contains('=') {
        return false;
    }

    // 严格按词法 token 切片比较，绝不拼接空格字符串（防止带空格参数导致词边界伪造）
    let (prefix_str, allow_extra) = match pattern.strip_suffix(" *") {
        Some(prefix) => (prefix, true),
        None => (pattern, false),
    };
    let prefix_words: Vec<&str> = prefix_str.split_ascii_whitespace().collect();
    if prefix_words.is_empty() || words.len() < prefix_words.len() {
        return false;
    }
    if !allow_extra && words.len() != prefix_words.len() {
        return false;
    }
    if !prefix_words
        .iter()
        .zip(words.iter())
        .all(|(p, w)| w.as_str() == *p)
    {
        return false;
    }

    let subcmd = prefix_words.get(1).copied();
    scoped_arguments_safe(first.as_str(), subcmd, &words[prefix_words.len()..])
}
