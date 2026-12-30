//! 安全开发命令前缀匹配与 Git / Cargo 白名单参数校验。

use super::super::scoped_approval::is_safe_scope_word;
use super::contains_parent_path_traversal;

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

pub(super) fn allowed_dev_arguments(words: &[String]) -> bool {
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

pub(super) fn matches_command_prefix(cmd: &str, prefix: &str) -> bool {
    if cmd == prefix {
        return true;
    }
    cmd.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}
