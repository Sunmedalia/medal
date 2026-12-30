//! 基于 `rustyline::Helper` 的交互式行编辑器扩展：Tab 补全、参数提示、语法高亮与多行校验。

use std::borrow::Cow::{self, Borrowed, Owned};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use ignore::WalkBuilder;
use rustyline::completion::{Completer, Pair};
use rustyline::highlight::{CmdKind, Highlighter};
use rustyline::hint::Hinter;
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
use rustyline::{Context, Helper};

use crate::commands::{ArgCompleterKind, CommandMeta, SlashCommandRegistry};

const MAX_PATH_CANDIDATES: usize = 200;

/// 提供给补全器与提示器的线程安全实时快照。
#[derive(Debug, Clone)]
pub struct CompletionSnapshot {
    /// 已注册全部斜杠命令的补全与提示元数据。
    pub commands: Vec<CommandMeta>,
    /// 所有命令名及别名（用于补全 `/cmd` 与 `/help <cmd>`）。
    pub all_names: Vec<String>,
    /// 合并目录中的可用模型 ID 列表（用于 `/model <id>` 补全）。
    pub model_ids: Vec<String>,
    /// 当前工作区根目录（用于 `@path` 与文件参数补全）。
    pub workspace_root: PathBuf,
}

impl CompletionSnapshot {
    /// 从注册表与目录构造最新补全快照。
    pub fn build(
        registry: &SlashCommandRegistry,
        model_ids: Vec<String>,
        workspace_root: PathBuf,
    ) -> Self {
        Self {
            commands: registry.all_commands().into_iter().cloned().collect(),
            all_names: registry.all_names_and_aliases(),
            model_ids,
            workspace_root,
        }
    }
}

/// 共享的编辑器补全状态句柄。
pub type SharedCompletionState = Arc<RwLock<CompletionSnapshot>>;

/// `medal` 交互式终端输入助手：整合补全、内联提示、语法高亮与多行输入校验。
#[derive(Debug, Clone)]
pub struct MedalHelper {
    state: SharedCompletionState,
    use_color: bool,
}

impl MedalHelper {
    /// 创建编辑器辅助实例。
    pub const fn new(state: SharedCompletionState, use_color: bool) -> Self {
        Self { state, use_color }
    }
}

impl Helper for MedalHelper {}

impl Completer for MedalHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let prefix = &line[..pos.min(line.len())];
        let Ok(snap) = self.state.try_read() else {
            return Ok((pos, Vec::new()));
        };

        // 1. 补全行首 `/command`（无空白分隔）
        let trimmed_start = prefix.len() - prefix.trim_start().len();
        let active_slice = &prefix[trimmed_start..];
        if let Some(after_slash) = active_slice.strip_prefix('/') {
            if !after_slash.contains(char::is_whitespace) {
                let needle = after_slash.to_ascii_lowercase();
                let mut pairs: Vec<Pair> = snap
                    .all_names
                    .iter()
                    .filter(|name| name.starts_with(&needle))
                    .map(|name| Pair {
                        display: format!("/{name}"),
                        replacement: format!("/{name}"),
                    })
                    .collect();
                if pairs.is_empty() {
                    pairs = snap
                        .all_names
                        .iter()
                        .filter(|name| name.contains(&needle))
                        .map(|name| Pair {
                            display: format!("/{name}"),
                            replacement: format!("/{name}"),
                        })
                        .collect();
                }
                return Ok((trimmed_start, pairs));
            }

            // 2. 补全 `/cmd <arg>` 的参数片段
            if let Some((cmd_raw, rest)) = after_slash.split_once(char::is_whitespace) {
                let arg_part = rest.trim_start_matches(char::is_whitespace);
                let arg_start = prefix.len() - arg_part.len();
                let pairs = complete_command_arg(&snap, cmd_raw, arg_part);
                return Ok((arg_start, pairs));
            }
        }

        // 3. 补全 `@path` 工作区路径引用
        if let Some((token_start, needle)) = find_at_completion_prefix(prefix) {
            let pairs = complete_workspace_paths(&snap.workspace_root, needle, "@");
            return Ok((token_start, pairs));
        }

        Ok((pos, Vec::new()))
    }
}

impl Hinter for MedalHelper {
    type Hint = String;

    fn hint(&self, line: &str, pos: usize, _ctx: &Context<'_>) -> Option<String> {
        if pos < line.len() || line.trim().is_empty() {
            return None;
        }
        let trimmed = line.trim_start();
        let after_slash = trimmed.strip_prefix('/')?;
        let snap = self.state.try_read().ok()?;

        if !after_slash.contains(char::is_whitespace) {
            let cmd = find_command_meta(&snap, after_slash)?;
            return Some(match &cmd.arg_hint {
                Some(h) => format!(" {h} — {}", cmd.summary),
                None => format!(" — {}", cmd.summary),
            });
        }

        let (cmd_name, rest) = after_slash.split_once(char::is_whitespace)?;
        if !rest.trim().is_empty() {
            return None;
        }
        let cmd = find_command_meta(&snap, cmd_name)?;
        cmd.arg_hint.clone()
    }
}

impl Highlighter for MedalHelper {
    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        if !self.use_color || line.is_empty() {
            return Borrowed(line);
        }

        let trimmed_start = line.len() - line.trim_start().len();
        let leading = &line[..trimmed_start];
        let rest = &line[trimmed_start..];

        if let Some(after_slash) = rest.strip_prefix('/') {
            let split_at = after_slash
                .find(char::is_whitespace)
                .map_or(rest.len(), |idx| idx + 1);
            let (cmd_tok, tail) = rest.split_at(split_at);
            return Owned(format!("{leading}\x1b[36m{cmd_tok}\x1b[0m{tail}"));
        }

        if let Some(after_bang) = rest.strip_prefix('!') {
            return Owned(format!("{leading}\x1b[33m!\x1b[0m{after_bang}"));
        }

        Borrowed(line)
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        if self.use_color {
            Owned(format!("\x1b[2m{hint}\x1b[0m"))
        } else {
            Borrowed(hint)
        }
    }

    fn highlight_char(&self, _line: &str, _pos: usize, _kind: CmdKind) -> bool {
        self.use_color
    }
}

impl Validator for MedalHelper {
    fn validate(&self, ctx: &mut ValidationContext) -> rustyline::Result<ValidationResult> {
        if is_multiline_incomplete(ctx.input()) {
            Ok(ValidationResult::Incomplete)
        } else {
            Ok(ValidationResult::Valid(None))
        }
    }
}

/// 判断输入是否处于未闭合的多行状态（行尾 `\` 续行或未闭合 ```` ``` ```` 代码围栏）。
pub fn is_multiline_incomplete(input: &str) -> bool {
    let trimmed_end = input.trim_end_matches(['\r', '\n']);
    let trailing_bs = trimmed_end.chars().rev().take_while(|&c| c == '\\').count();
    if trailing_bs % 2 == 1 {
        return true;
    }

    let fence_count = input
        .lines()
        .filter(|line| line.trim_start().starts_with("```"))
        .count();
    fence_count % 2 == 1
}

/// 将交互式多行编辑器中以行尾 `\` 续行的内容规范合并为自然文本。
pub fn normalize_multiline_submission(raw: &str) -> String {
    raw.replace("\\\r\n", "\n").replace("\\\n", "\n")
}

fn find_command_meta<'a>(snap: &'a CompletionSnapshot, query: &str) -> Option<&'a CommandMeta> {
    let key = query.to_ascii_lowercase();
    snap.commands
        .iter()
        .find(|m| m.name == key || m.aliases.iter().any(|a| a == &key))
}

fn complete_command_arg(snap: &CompletionSnapshot, cmd_raw: &str, arg_prefix: &str) -> Vec<Pair> {
    let Some(meta) = find_command_meta(snap, cmd_raw) else {
        return Vec::new();
    };
    let needle = arg_prefix.to_ascii_lowercase();

    let static_choices: &[&str] = match meta.completer {
        ArgCompleterKind::PolicyMode => &[
            "standard",
            "plan",
            "auto-edit",
            "bypass-approvals",
            "dangerously-bypass-all",
        ],
        ArgCompleterKind::Effort => &["low", "medium", "high", "xhigh", "max", "off"],
        ArgCompleterKind::PermissionsAction => &["list", "add", "remove", "reset"],
        ArgCompleterKind::MemoryAction => &["list", "reload"],
        ArgCompleterKind::ReviewFlag => &["--uncommitted", "--base", "--commit"],
        ArgCompleterKind::ProviderId => &["anthropic", "openai", "deepseek", "openrouter"],
        ArgCompleterKind::ModelsAction => &["list", "show", "sync"],
        ArgCompleterKind::ConfigAction => &["show", "path", "edit", "reload"],
        ArgCompleterKind::DoctorAction => &["report", "fix"],
        ArgCompleterKind::SessionsAction => &["all", "show", "delete"],
        ArgCompleterKind::FullscreenArg => &["toggle", "on", "off"],
        ArgCompleterKind::StatusBarArg => {
            &["edit", "balanced", "rich", "minimal", "compact", "reset"]
        }
        ArgCompleterKind::CommandName => {
            return snap
                .all_names
                .iter()
                .filter(|n| n.starts_with(&needle))
                .map(simple_pair)
                .collect();
        }
        ArgCompleterKind::ModelId => {
            return snap
                .model_ids
                .iter()
                .filter(|id| {
                    let lower = id.to_ascii_lowercase();
                    lower.starts_with(&needle) || lower.contains(&needle)
                })
                .map(simple_pair)
                .collect();
        }
        ArgCompleterKind::PlanArg => {
            let mut choices: Vec<Pair> = ["off", "exit"]
                .iter()
                .filter(|s| s.starts_with(&needle))
                .map(simple_pair)
                .collect();
            choices.extend(complete_workspace_paths(
                &snap.workspace_root,
                arg_prefix,
                "",
            ));
            return choices;
        }
        ArgCompleterKind::FilePath => {
            return complete_workspace_paths(&snap.workspace_root, arg_prefix, "");
        }
        ArgCompleterKind::None | ArgCompleterKind::SessionId => return Vec::new(),
    };

    static_choices
        .iter()
        .filter(|s| s.starts_with(&needle))
        .map(simple_pair)
        .collect()
}

fn simple_pair(value: impl AsRef<str>) -> Pair {
    let s = value.as_ref().to_owned();
    Pair {
        display: s.clone(),
        replacement: s,
    }
}

fn find_at_completion_prefix(before_cursor: &str) -> Option<(usize, &str)> {
    let at_idx = before_cursor.rfind('@')?;
    if at_idx > 0 {
        let prev = before_cursor[..at_idx].chars().next_back()?;
        if !prev.is_whitespace() && !matches!(prev, '(' | '[' | '"') {
            return None;
        }
    }
    let after = &before_cursor[at_idx + 1..];
    if after.chars().any(char::is_whitespace) {
        return None;
    }
    Some((at_idx, after))
}

fn complete_workspace_paths(
    workspace_root: &std::path::Path,
    needle: &str,
    prefix: &str,
) -> Vec<Pair> {
    let needle_lower = needle.to_ascii_lowercase();
    let walker = WalkBuilder::new(workspace_root)
        .max_depth(Some(5))
        .hidden(false)
        .filter_entry(|e| e.file_name() != ".git" && e.file_name() != "target")
        .build();

    let mut items = Vec::new();
    for entry in walker.flatten() {
        let path = entry.path();
        if path == workspace_root {
            continue;
        }
        let Ok(rel) = path.strip_prefix(workspace_root) else {
            continue;
        };
        let mut rel_str = rel.display().to_string();
        if path.is_dir() {
            rel_str.push('/');
        }
        let lower = rel_str.to_ascii_lowercase();
        if needle_lower.is_empty()
            || lower.starts_with(&needle_lower)
            || lower.contains(&needle_lower)
        {
            items.push(Pair {
                display: format!("{prefix}{rel_str}"),
                replacement: format!("{prefix}{rel_str}"),
            });
            if items.len() >= MAX_PATH_CANDIDATES {
                break;
            }
        }
    }
    items.sort_by(|a, b| a.display.cmp(&b.display));
    items
}

#[cfg(test)]
mod tests {
    use rustyline::history::DefaultHistory;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn helper_completes_commands_args_at_paths_and_validates_multiline() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let reg = SlashCommandRegistry::build(Vec::new());
        let snap = CompletionSnapshot::build(
            &reg,
            vec!["claude-sonnet-5-6".to_owned(), "gpt-6.3-astra".to_owned()],
            dir.path().to_path_buf(),
        );
        let helper = MedalHelper::new(Arc::new(RwLock::new(snap)), false);
        let history = DefaultHistory::new();
        let ctx = Context::new(&history);

        let (start, cmds) = helper.complete("/mo", 3, &ctx).unwrap();
        assert_eq!(start, 0);
        assert!(cmds.iter().any(|p| p.replacement == "/mode"));
        assert!(cmds.iter().any(|p| p.replacement == "/model"));

        let (_, modes) = helper.complete("/mode pl", 8, &ctx).unwrap();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].replacement, "plan");

        let (at_start, paths) = helper.complete("check @src/ma", 13, &ctx).unwrap();
        assert_eq!(at_start, 6);
        assert!(paths.iter().any(|p| p.replacement == "@src/main.rs"));

        let hint = helper.hint("/fork", 5, &ctx).unwrap();
        assert!(hint.contains("<entry_id|prefix>"));

        assert!(is_multiline_incomplete("hello \\"));
        assert!(is_multiline_incomplete("```rust\nfn a() {}"));
        assert!(!is_multiline_incomplete("```rust\nfn a() {}\n```"));
        assert!(!is_multiline_incomplete("/compact\n"));
        assert_eq!(normalize_multiline_submission("a\\\nb"), "a\nb");
    }
}
