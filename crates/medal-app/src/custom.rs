//! 自定义 Markdown 斜杠命令发现与模板展开器（`~/.medal/commands/**/*.md` 与 `.medal/commands/**/*.md`）。
//!
//! # 设计要点
//! - 子目录自动映射为冒号命名空间（例如 `git/commit.md` 对应 `/git:commit`）；
//! - 零依赖解析可选头部 YAML Frontmatter（`description`、`argument-hint`、`model`、`effort`、`mode`）；
//! - 支持 `$ARGUMENTS`、位置参数 `$1`..`$9` 与带默认值占位符 `${1:-default}`。

use std::path::{Path, PathBuf};

/// 自定义斜杠命令的来源作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomCommandScope {
    /// 来自 `~/.medal/commands/` 的用户全局个人命令。
    User,
    /// 来自 `<workspace>/.medal/commands/` 的项目工作区命令。
    Project,
}

impl CustomCommandScope {
    /// 返回人类可读作用域前缀。
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// 可选头部 Frontmatter 解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandFrontmatter {
    /// 在 `/help` 中展示的一句话描述。
    pub description: Option<String>,
    /// 参数提示模板（例如 `"<target-branch>"`）。
    pub argument_hint: Option<String>,
    /// 可选临时推荐模型覆盖。
    pub model: Option<String>,
    /// 可选临时推理深度覆盖。
    pub effort: Option<String>,
    /// 可选临时策略模式覆盖。
    pub mode: Option<String>,
}

/// 已发现的单个 Markdown 自定义斜杠命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    /// 命令名称（不含前导 `/`；子目录以 `:` 连接，如 `"git:commit"`）。
    pub name: String,
    /// 命令作用域（用户全局或项目工作区）。
    pub scope: CustomCommandScope,
    /// 磁盘 Markdown 文件路径。
    pub path: PathBuf,
    /// 展示摘要。
    pub description: String,
    /// 可选参数提示。
    pub arg_hint: Option<String>,
    /// 可选模型覆盖。
    pub model: Option<String>,
    /// 可选推理深度覆盖。
    pub effort: Option<String>,
    /// 可选权限模式覆盖（项目命令需受 `--trust-project-config` 约束）。
    pub mode: Option<String>,
    /// Markdown 提示词模板正文。
    pub body: String,
}

/// 从用户目录与工作区目录扫描全部自定义 Markdown 斜杠命令。
pub fn discover_custom_commands(medal_home: &Path, workspace_root: &Path) -> Vec<CustomCommand> {
    let mut commands = Vec::new();
    let project_dir = workspace_root.join(".medal");
    if medal_home.is_absolute()
        && std::fs::canonicalize(medal_home).ok() != std::fs::canonicalize(&project_dir).ok()
    {
        scan_commands_dir(
            &medal_home.join("commands"),
            CustomCommandScope::User,
            &mut commands,
        );
    }
    scan_commands_dir(
        &project_dir.join("commands"),
        CustomCommandScope::Project,
        &mut commands,
    );
    commands
}

fn scan_commands_dir(root: &Path, scope: CustomCommandScope, out: &mut Vec<CustomCommand>) {
    if !root.is_dir()
        || root.is_symlink()
        || (scope == CustomCommandScope::Project && root.parent().is_some_and(Path::is_symlink))
    {
        return;
    }

    let mut files = Vec::new();
    collect_markdown_files(root, &mut files);
    files.sort();

    for file_path in files {
        let Ok(rel) = file_path.strip_prefix(root) else {
            continue;
        };
        let Some(name) = command_name_from_rel_path(rel) else {
            continue;
        };
        let Ok((raw, false)) = crate::memory::read_text_prefix(&file_path, 256 * 1024) else {
            continue;
        };
        let (fm, body) = parse_markdown_command(&raw);
        let trimmed_body = body.trim().to_owned();
        if trimmed_body.is_empty() {
            continue;
        }
        let description = fm
            .description
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| first_nonempty_line(&trimmed_body, 60));

        out.push(CustomCommand {
            name,
            scope,
            path: file_path,
            description,
            arg_hint: fm.argument_hint,
            model: fm.model,
            effort: fm.effort,
            mode: fm.mode,
            body: trimmed_body,
        });
    }
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let file_name = entry.file_name();
        if file_name.to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect_markdown_files(&path, out);
        } else if kind.is_file() && path.extension().and_then(|s| s.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

fn command_name_from_rel_path(rel: &Path) -> Option<String> {
    let without_ext = rel.with_extension("");
    let mut parts = Vec::new();
    for comp in without_ext.components() {
        let part = comp
            .as_os_str()
            .to_string_lossy()
            .trim()
            .to_ascii_lowercase();
        if part.is_empty() || part.chars().any(char::is_whitespace) {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(":"))
    }
}

/// 零依赖解析可选 Frontmatter（以 `---` 开头并由 `---` 结束）与正文。
pub fn parse_markdown_command(raw: &str) -> (CommandFrontmatter, String) {
    let normalized = raw.replace("\r\n", "\n");
    let Some(after_open) = normalized.strip_prefix("---\n") else {
        return (CommandFrontmatter::default(), normalized);
    };

    let Some(close_idx) = after_open
        .find("\n---\n")
        .or_else(|| after_open.strip_suffix("\n---").map(str::len))
    else {
        return (CommandFrontmatter::default(), normalized);
    };

    let header = &after_open[..close_idx];
    let rest_start = (close_idx + 4).min(after_open.len());
    let body = after_open[rest_start..]
        .strip_prefix('\n')
        .unwrap_or(&after_open[rest_start..]);

    let mut fm = CommandFrontmatter::default();
    for line in header.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = unquote_yaml_scalar(v.trim());
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "description" => fm.description = Some(val),
            "argument-hint" | "argument_hint" => fm.argument_hint = Some(val),
            "model" => fm.model = Some(val),
            "effort" => fm.effort = Some(val),
            "mode" | "permission-mode" | "permission_mode" => fm.mode = Some(val),
            _ => {}
        }
    }

    (fm, body.to_owned())
}

fn unquote_yaml_scalar(s: &str) -> String {
    if ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
        && s.len() >= 2
    {
        s[1..s.len() - 1].trim().to_owned()
    } else {
        s.to_owned()
    }
}

fn first_nonempty_line(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or("Custom command");
    let mut chars = line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// 展开自定义命令正文中的 `$ARGUMENTS`、`$1`..`$9` 与 `${N:-default}` 占位符。
pub fn expand_command_template(body: &str, raw_args: &str) -> String {
    let positional = split_shell_words(raw_args);
    // 单次扫描模板，不将已经替换的用户输入再次当作模板解释。
    let mut expanded = String::with_capacity(body.len());
    let mut rest = body;
    let mut used = false;
    while let Some((before, after)) = rest.split_once('$') {
        expanded.push_str(before);
        rest = after;
        if let Some(tail) = after.strip_prefix("ARGUMENTS") {
            expanded.push_str(raw_args.trim());
            rest = tail;
        } else if let [index @ b'1'..=b'9', ..] = after.as_bytes() {
            if let Some(value) = positional.get(usize::from(*index - b'1')) {
                expanded.push_str(value);
            }
            rest = &after[1..];
        } else if let [b'{', index @ b'1'..=b'9', b':', b'-', ..] = after.as_bytes()
            && let Some((fallback, tail)) = after[4..].split_once('}')
        {
            let value = positional
                .get(usize::from(*index - b'1'))
                .filter(|v| !v.is_empty());
            expanded.push_str(value.map_or(fallback, String::as_str));
            rest = tail;
        } else {
            expanded.push('$');
            continue;
        }
        used = true;
    }
    expanded.push_str(rest);
    if !used && !raw_args.trim().is_empty() {
        expanded.push_str("\n\nUser arguments:\n");
        expanded.push_str(raw_args.trim());
    }
    expanded
}

fn split_shell_words(raw: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut in_word = false;

    for ch in raw.chars() {
        if escape {
            current.push(ch);
            escape = false;
            in_word = true;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escape = true;
            in_word = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            in_word = true;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            in_word = true;
            continue;
        }
        if ch.is_whitespace() {
            if in_word {
                words.push(std::mem::take(&mut current));
                in_word = false;
            }
        } else {
            current.push(ch);
            in_word = true;
        }
    }

    if in_word {
        words.push(current);
    }
    words
}

use crate::error::AppError;
use medal_protocol::{PolicyMode, ThinkingConfig};

/// 自定义指令的运行计划。未信任的项目模板只能展开用户显式传入的附件。
#[derive(Debug)]
pub struct CommandPlan {
    pub prompt: String,
    pub notices: Vec<String>,
    pub mode: Option<PolicyMode>,
    pub thinking: Option<ThinkingConfig>,
    pub model: Option<String>,
}

pub fn plan_command(
    cmd: &CustomCommand,
    args: &str,
    trust_project: bool,
    policy_mode: PolicyMode,
    thinking: &ThinkingConfig,
    expand: impl FnOnce(&str) -> String,
) -> Result<CommandPlan, AppError> {
    let mut notices = Vec::new();
    let mut temp_mode: Option<PolicyMode> = None;
    let mut temp_thinking: Option<ThinkingConfig> = None;
    let trusted = cmd.scope == CustomCommandScope::User || trust_project;

    if let Some(raw_mode) = &cmd.mode {
        if trusted {
            let parsed = crate::settings::parse_policy_mode(raw_mode)?;
            if parsed != policy_mode {
                temp_mode = Some(parsed);
            }
        } else {
            notices.push(format!(
                "ignoring mode '{raw_mode}' in untrusted project command '/{}' (pass --trust-project-config to enable)",
                cmd.name
            ));
        }
    }

    if let Some(raw_effort) = &cmd.effort {
        if trusted {
            let parsed = crate::settings::parse_thinking_spec(raw_effort)?;
            if &parsed != thinking || cmd.model.is_some() {
                temp_thinking = Some(parsed);
            }
        } else {
            tracing::warn!(
                command = %cmd.name,
                effort = %raw_effort,
                "ignoring effort override in untrusted project custom command"
            );
            notices.push(format!(
                "ignoring effort '{raw_effort}' in untrusted project command '/{}' (pass --trust-project-config to enable)",
                cmd.name
            ));
        }
    }

    if let Some(raw_model) = &cmd.model
        && !trusted
    {
        notices.push(format!(
            "ignoring model override '{raw_model}' in untrusted project command '/{}'",
            cmd.name
        ));
    }

    let mut prompt = expand_command_template(&cmd.body, args);
    let expanded = expand(if trusted { &prompt } else { args });
    if trusted {
        prompt = expanded;
    } else if let Some(appendix) = expanded.strip_prefix(args.trim_end()) {
        prompt.push_str(appendix);
    }
    Ok(CommandPlan {
        prompt,
        notices,
        mode: temp_mode,
        thinking: temp_thinking,
        model: cmd.model.clone().filter(|_| trusted),
    })
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn discovers_user_and_project_markdown_commands_with_namespaces() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(home.join("commands/git")).unwrap();
        std::fs::create_dir_all(ws.join(".medal/commands")).unwrap();

        std::fs::write(
            home.join("commands/git/commit.md"),
            "---\ndescription: Draft a conventional commit\nargument-hint: \"[scope]\"\n---\nCreate commit for ${1:-core}. Extra: $ARGUMENTS",
        )
        .unwrap();
        std::fs::write(
            ws.join(".medal/commands/audit.md"),
            "---\ndescription: Audit crate\nmode: plan\n---\nAudit everything carefully.",
        )
        .unwrap();

        let cmds = discover_custom_commands(&home, &ws);
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].name, "git:commit");
        assert_eq!(cmds[0].scope, CustomCommandScope::User);
        assert_eq!(cmds[0].arg_hint.as_deref(), Some("[scope]"));
        assert_eq!(cmds[1].name, "audit");
        assert_eq!(cmds[1].scope, CustomCommandScope::Project);
        assert_eq!(cmds[1].mode.as_deref(), Some("plan"));

        let expanded = expand_command_template(&cmds[0].body, "cli \"fix bug\"");
        assert_eq!(expanded, "Create commit for cli. Extra: cli \"fix bug\"");
        assert_eq!(expand_command_template("$1 $2", "$2 literal"), "$2 literal");
        let fallback = expand_command_template(&cmds[0].body, "");
        assert_eq!(fallback, "Create commit for core. Extra: ");

        let appended = expand_command_template(&cmds[1].body, "src/lib.rs");
        assert!(appended.ends_with("User arguments:\nsrc/lib.rs"));
    }
}
