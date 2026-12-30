//! 可扩展斜杠命令注册表、命令元信息与自定义 Markdown 命令调度中心。

pub mod builtin;
pub use medal_app::custom;

use std::collections::BTreeMap;
use std::sync::Arc;

use medal_core::{PolicyRule, SessionHandle};
use medal_protocol::{AgentEvent, EntryId, PolicyMode, SessionId, ThinkingConfig};
use medal_provider::ModelCatalog;
use medal_tools::{BackgroundShellManager, FileReadTracker};
use tokio::sync::mpsc;

use crate::config::ResolvedConfig;
use crate::error::CliError;
use crate::render::CommandSink;

pub use custom::{
    CommandFrontmatter, CustomCommand, CustomCommandScope, discover_custom_commands,
    expand_command_template,
};

/// 斜杠命令所属功能分类（用于 `/help` 清晰分组展示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommandCategory {
    /// 会话生命周期、恢复、分叉、回退与导出。
    Session,
    /// 模型切换、思考强度与权限模式控制。
    ModelAndMode,
    /// 上下文预算诊断、手动压缩与 Token 费用账单。
    ContextAndCost,
    /// 研发工作流（Diff 预览、代码审查、项目记忆与初始化）。
    Workflow,
    /// 系统工具表、配置查看、诊断检查与退出帮助。
    Diagnostics,
    /// 用户或工作区 `.medal/commands/` 发现的自定义 Markdown 命令。
    Custom,
}

impl CommandCategory {
    /// 返回人类可读分类标题。
    pub const fn title(self) -> &'static str {
        match self {
            Self::Session => "Session & DAG",
            Self::ModelAndMode => "Model & Permissions",
            Self::ContextAndCost => "Context & Cost",
            Self::Workflow => "Coding Workflows",
            Self::Diagnostics => "Diagnostics & General",
            Self::Custom => "Custom Commands",
        }
    }
}

/// 面向编辑器的参数动态补全策略分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgCompleterKind {
    /// 无参数或自由文本参数。
    None,
    /// 补全斜杠命令名（用于 `/help <cmd>`）。
    CommandName,
    /// 补全策略模式名（用于 `/mode <mode>`）。
    PolicyMode,
    /// 补全推理思考强度（用于 `/effort <level>`）。
    Effort,
    /// 补全模型 ID（用于 `/model <id>`）。
    ModelId,
    /// 补全本地会话 ID（用于 `/resume <id>`）。
    SessionId,
    /// 补全策略模式开闭或工作区路径。
    PlanArg,
    /// 补全权限管理子动作（`list` / `reset`）。
    PermissionsAction,
    /// 补全记忆管理子动作（`list` / `reload`）。
    MemoryAction,
    /// 补全代码审查参数（`--uncommitted` / `--base` / `--commit`）。
    ReviewFlag,
    /// 补全文件/目录相对路径（用于 `/diff` / `/export`）。
    FilePath,
    /// 补全模型提供商 ID（用于 `/login <provider>` 与 `/logout <provider>`）。
    ProviderId,
    /// 补全 `/models` 子动作（`list` / `show` / `sync`）。
    ModelsAction,
    /// 补全 `/config` 子动作（`show` / `path` / `edit` / `reload`）。
    ConfigAction,
    /// 补全 `/doctor` 子动作（`report` / `fix`）。
    DoctorAction,
    /// 补全 `/sessions` 子动作（`all` / `show` / `delete`）。
    SessionsAction,
    /// 补全 `/fullscreen` 子动作（`toggle` / `on` / `off`）。
    FullscreenArg,
    /// 补全 `/statusbar` 预设或编辑指令（`edit` / `balanced` / `rich` / `minimal` / `compact` / `reset`）。
    StatusBarArg,
}

/// 单条斜杠命令的静态说明与补全元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandMeta {
    /// 主命令名（不含前导 `/`）。
    pub name: String,
    /// 等效别名列表（不含前导 `/`）。
    pub aliases: Vec<String>,
    /// 功能分类。
    pub category: CommandCategory,
    /// 参数签名提示（例如 `"[focus]"` 或 `"<entry_id>"`）。
    pub arg_hint: Option<String>,
    /// 在 `/help` 总览中展示的单行摘要。
    pub summary: String,
    /// 详细多行用法说明（用于 `/help <cmd>`）。
    pub usage: String,
    /// 参数动态补全策略。
    pub completer: ArgCompleterKind,
}

/// 命令执行后通知前端调度器采取的下一步动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    /// 命令已在本地完成，继续等待用户输入。
    Continue,
    /// 需要将生成的提示词送入智能体主推理循环。
    SubmitPrompt {
        /// 待提交给模型的最终提示正文。
        prompt: String,
        /// 在终端展示的简短来源标签（如 `"review"` 或自定义命令名）。
        label: Option<String>,
        /// 是否仅在本轮推理期间临时切换策略模式（结束后自动恢复）。
        temporary_mode: Option<PolicyMode>,
        /// 是否仅在本轮推理期间临时切换思考强度（结束后自动恢复）。
        temporary_thinking: Option<ThinkingConfig>,
        /// 受信任命令的一次性模型覆盖。
        temporary_model: Option<String>,
    },
    /// 请求热切换模型与 Provider（由 `SessionController` 负责重建连接与预算）。
    SwitchModel {
        /// 目标模型或 `provider/model` 规格。
        model_spec: String,
    },
    /// 请求切换到另一条历史会话。
    SwitchSession {
        /// 目标会话 ID。
        session_id: SessionId,
        /// 可选分叉起点节点。
        fork_entry: Option<EntryId>,
    },
    /// 请求开启一条全新空会话（`/new` / `/clear`）。
    NewSession {
        /// 可选同步切换的模型。
        model_override: Option<String>,
    },
    /// 重新扫描项目记忆文件与自定义 Markdown 命令。
    ReloadMemory,
    /// 打开凭据/网关交互配置面板（`/login`）。
    OpenAuth {
        /// 可选预先聚焦的提供商标识。
        provider_id: Option<String>,
    },
    /// 移除已保存的提供商密钥（`/logout`）。
    LogoutProvider {
        /// 可选指定提供商（为空时交互选择或注销当前提供商）。
        provider_id: Option<String>,
    },
    /// 打开交互式配置面板（`/settings` / `/config edit`）。
    OpenSettings,
    /// 切换或显式开关 `/fullscreen` 全屏工作区模式。
    SetFullscreen(Option<bool>),
    /// 打开 `/statusbar` 底部状态栏自定义面板。
    OpenStatusBar,
    /// 打开交互式健康诊断与一键修复面板（`/doctor`）。
    OpenDoctor {
        /// 是否直接触发安全自动修复。
        auto_fix: bool,
    },
    /// 从 `models.dev` 同步模型目录缓存（`/models sync`）。
    SyncModelsCatalog,
    /// 从磁盘重新加载全局/项目配置与凭据并热更新运行时（`/config reload`）。
    ReloadConfig,
    /// 添加一条用户权限规则、持久化到 `config.toml` 并立即热更新策略引擎（`/permissions add`）。
    AddPermissionRule(PolicyRule),
    /// 按 1-based 序号或规则 ID 移除一条用户权限规则、持久化并热更新策略引擎（`/permissions remove`）。
    RemovePermissionRule(String),
    /// 退出交互会话。
    Exit,
}

/// 传递给内建斜杠命令处理器的借用上下文。
pub struct CommandExecContext<'a, S: CommandSink> {
    /// 当前解析后的生效配置。
    pub cfg: &'a mut ResolvedConfig,
    /// 合并后的模型目录。
    pub catalog: &'a ModelCatalog,
    /// 已完成认证或配置的可用模型清单（`<provider>/<model>`）。
    pub ready_models: Vec<String>,
    /// 命令注册表只读引用（供 `/help` 与 `/doctor` 检查）。
    pub registry: &'a SlashCommandRegistry,
    /// 当前会话运行时控制句柄。
    pub handle: &'a SessionHandle,
    /// 下行事件流接收端（用于等待控制面确认事件）。
    pub events: &'a mut mpsc::Receiver<AgentEvent>,
    /// 前端无关的终端输出接收器。
    pub renderer: &'a mut S,
    /// 当前会话 ID。
    pub session_id: SessionId,
    /// 当前活跃分支头节点。
    pub head_entry_id: &'a mut Option<EntryId>,
    /// 当前运行时生效策略模式。
    pub policy_mode: &'a mut PolicyMode,
    /// 切入 `Plan` 前记录的最近非规划模式（供 `/plan off` 恢复）。
    pub previous_non_plan_mode: &'a mut Option<PolicyMode>,
    /// 会话级后台沙箱 Shell 管理器（供 `/bg` 查询与停止后台任务）。
    pub bg_shells: Arc<BackgroundShellManager>,
    /// 会话级文件已读快照追踪器（供 `/rewind`、`/fork`、`/compact` 成功后清空基线）。
    pub file_tracker: Arc<FileReadTracker>,
}

impl<S: CommandSink> std::fmt::Debug for CommandExecContext<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandExecContext")
            .field("session_id", &self.session_id)
            .field("policy_mode", &self.policy_mode)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
enum RegisteredTarget {
    Builtin,
    Custom(CustomCommand),
}

#[derive(Debug, Clone)]
struct RegisteredEntry {
    meta: CommandMeta,
    target: RegisteredTarget,
}

/// 统一管理所有内建斜杠命令与自定义 Markdown 命令的确定性注册表。
#[derive(Debug, Clone)]
pub struct SlashCommandRegistry {
    primary: BTreeMap<String, RegisteredEntry>,
    aliases: BTreeMap<String, String>,
    custom_count: usize,
}

impl SlashCommandRegistry {
    /// 注册全部内建命令并叠加已发现的用户/项目自定义命令。
    pub fn build(custom_commands: Vec<CustomCommand>) -> Self {
        let mut reg = Self {
            primary: BTreeMap::new(),
            aliases: BTreeMap::new(),
            custom_count: 0,
        };

        for meta in builtin::builtin_command_metas() {
            reg.insert_primary(meta, RegisteredTarget::Builtin);
        }

        for cmd in custom_commands {
            reg.register_custom(cmd);
        }

        reg
    }

    fn insert_primary(&mut self, meta: CommandMeta, target: RegisteredTarget) {
        let primary_name = meta.name.clone();
        for alias in &meta.aliases {
            self.aliases
                .entry(alias.clone())
                .or_insert_with(|| primary_name.clone());
        }
        self.primary
            .insert(primary_name, RegisteredEntry { meta, target });
    }

    fn register_custom(&mut self, cmd: CustomCommand) {
        self.custom_count = self.custom_count.saturating_add(1);
        let scoped_name = format!("{}:{}", cmd.scope.prefix(), cmd.name);
        let meta_for = |name: String| CommandMeta {
            name,
            aliases: Vec::new(),
            category: CommandCategory::Custom,
            arg_hint: cmd.arg_hint.clone(),
            summary: format!("[{}] {}", cmd.scope.prefix(), cmd.description),
            usage: format!(
                "Custom Markdown command ({})\nSource: {}\nUsage: /{}\n\n{}",
                cmd.scope.prefix(),
                cmd.path.display(),
                cmd.name,
                cmd.description
            ),
            completer: ArgCompleterKind::None,
        };

        // 总是提供显式命名空间入口（如 /user:audit 或 /project:audit），防止名称冲突不可访问。
        self.insert_primary(meta_for(scoped_name), RegisteredTarget::Custom(cmd.clone()));

        let is_builtin_collision = self
            .primary
            .get(&cmd.name)
            .is_some_and(|e| matches!(e.target, RegisteredTarget::Builtin))
            || self
                .aliases
                .get(&cmd.name)
                .and_then(|target| self.primary.get(target))
                .is_some_and(|e| matches!(e.target, RegisteredTarget::Builtin));

        if !is_builtin_collision
            && !cmd.name.starts_with("user:")
            && !cmd.name.starts_with("project:")
        {
            let can_bind_bare = match self.primary.get(&cmd.name) {
                None => true,
                Some(existing) => match &existing.target {
                    RegisteredTarget::Custom(prev) => {
                        cmd.scope == CustomCommandScope::Project
                            && prev.scope == CustomCommandScope::User
                    }
                    RegisteredTarget::Builtin => false,
                },
            };
            if can_bind_bare {
                self.insert_primary(meta_for(cmd.name.clone()), RegisteredTarget::Custom(cmd));
            }
        }
    }

    /// 返回已注册的内建斜杠命令总数。
    pub fn builtin_command_count(&self) -> usize {
        self.primary
            .values()
            .filter(|e| matches!(e.target, RegisteredTarget::Builtin))
            .count()
    }

    /// 返回已注册的自定义 Markdown 命令总数。
    pub const fn custom_command_count(&self) -> usize {
        self.custom_count
    }

    /// 按命令名或别名解析出规范主命令元信息。
    pub fn lookup(&self, name_or_alias: &str) -> Option<&CommandMeta> {
        let key = name_or_alias.trim_start_matches('/').to_ascii_lowercase();
        if let Some(entry) = self.primary.get(&key) {
            return Some(&entry.meta);
        }
        let target = self.aliases.get(&key)?;
        self.primary.get(target).map(|e| &e.meta)
    }

    /// 返回所有已注册主命令（按字典序稳定排列，便于展示与补全）。
    pub fn all_commands(&self) -> Vec<&CommandMeta> {
        self.primary.values().map(|e| &e.meta).collect()
    }

    /// 返回所有命令名与别名（供补全器候选使用）。
    pub fn all_names_and_aliases(&self) -> Vec<String> {
        let mut names: Vec<String> = self.primary.keys().cloned().collect();
        for alias in self.aliases.keys() {
            if !self.primary.contains_key(alias) {
                names.push(alias.clone());
            }
        }
        names.sort();
        names
    }

    /// 调度执行一条斜杠命令。
    pub async fn execute<S: CommandSink>(
        &self,
        name: &str,
        args: &str,
        ctx: &mut CommandExecContext<'_, S>,
    ) -> Result<CommandAction, CliError> {
        let key = name.trim_start_matches('/').to_ascii_lowercase();
        let resolved_name = self.aliases.get(&key).map_or(key.as_str(), String::as_str);

        let Some(entry) = self.primary.get(resolved_name) else {
            ctx.renderer.write_notice(&format!(
                "unknown command '/{key}'; type /help to list available commands"
            ))?;
            return Ok(CommandAction::Continue);
        };

        match &entry.target {
            RegisteredTarget::Builtin => {
                builtin::execute_builtin(&entry.meta.name, args, ctx).await
            }
            RegisteredTarget::Custom(custom_cmd) => execute_custom_command(custom_cmd, args, ctx),
        }
    }
}

fn execute_custom_command<S: CommandSink>(
    cmd: &CustomCommand,
    args: &str,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    resolve_custom_command_action(cmd, args, ctx.cfg, *ctx.policy_mode, ctx.renderer)
}

fn resolve_custom_command_action<S: CommandSink>(
    cmd: &CustomCommand,
    args: &str,
    cfg: &ResolvedConfig,
    policy_mode: PolicyMode,
    renderer: &mut S,
) -> Result<CommandAction, CliError> {
    let mut temp_mode: Option<PolicyMode> = None;
    let mut temp_thinking: Option<ThinkingConfig> = None;
    let trusted = cmd.scope == CustomCommandScope::User || cfg.trust_project_config;

    if let Some(raw_mode) = &cmd.mode {
        if trusted {
            let parsed = crate::config::parse_policy_mode(raw_mode)?;
            if parsed != policy_mode {
                temp_mode = Some(parsed);
            }
        } else {
            renderer.write_notice(&format!(
                "ignoring mode '{raw_mode}' in untrusted project command '/{}' (pass --trust-project-config to enable)",
                cmd.name
            ))?;
        }
    }

    if let Some(raw_effort) = &cmd.effort {
        if trusted {
            let parsed = crate::config::parse_thinking_spec(raw_effort)?;
            if parsed != cfg.thinking || cmd.model.is_some() {
                temp_thinking = Some(parsed);
            }
        } else {
            tracing::warn!(
                command = %cmd.name,
                effort = %raw_effort,
                "ignoring effort override in untrusted project custom command"
            );
            renderer.write_notice(&format!(
                "ignoring effort '{raw_effort}' in untrusted project command '/{}' (pass --trust-project-config to enable)",
                cmd.name
            ))?;
        }
    }

    if let Some(raw_model) = &cmd.model
        && !trusted
    {
        renderer.write_notice(&format!(
            "ignoring model override '{raw_model}' in untrusted project command '/{}'",
            cmd.name
        ))?;
    }

    let mut prompt = expand_command_template(&cmd.body, args);
    let expanded =
        crate::input::expand_at_mentions(if trusted { &prompt } else { args }, &cfg.workspace_root);
    if trusted {
        prompt = expanded.final_prompt;
    } else if let Some(appendix) = expanded.final_prompt.strip_prefix(args.trim_end()) {
        prompt.push_str(appendix);
    }
    Ok(CommandAction::SubmitPrompt {
        prompt,
        label: Some(format!("/{}", cmd.name)),
        temporary_mode: temp_mode,
        temporary_thinking: temp_thinking,
        temporary_model: cmd.model.clone().filter(|_| trusted),
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn registry_handles_aliases_and_custom_command_collision_namespaces() {
        let customs = vec![
            CustomCommand {
                name: "review".to_owned(),
                scope: CustomCommandScope::User,
                path: PathBuf::from("/tmp/u/review.md"),
                description: "my user review".to_owned(),
                arg_hint: None,
                model: None,
                effort: None,
                mode: None,
                body: "custom review body".to_owned(),
            },
            CustomCommand {
                name: "audit".to_owned(),
                scope: CustomCommandScope::User,
                path: PathBuf::from("/tmp/u/audit.md"),
                description: "user audit".to_owned(),
                arg_hint: None,
                model: None,
                effort: None,
                mode: None,
                body: "user audit".to_owned(),
            },
            CustomCommand {
                name: "audit".to_owned(),
                scope: CustomCommandScope::Project,
                path: PathBuf::from("/tmp/p/audit.md"),
                description: "project audit".to_owned(),
                arg_hint: None,
                model: None,
                effort: None,
                mode: None,
                body: "project audit".to_owned(),
            },
        ];

        let reg = SlashCommandRegistry::build(customs);
        assert_eq!(reg.custom_command_count(), 3);

        // 内建别名与命令优先级高于自定义同名命令；用户仍可通过 /user:review 访问。
        assert_eq!(reg.lookup("?").unwrap().name, "help");
        assert_eq!(
            reg.lookup("review").unwrap().category,
            CommandCategory::Workflow
        );
        assert_eq!(
            reg.lookup("user:review").unwrap().category,
            CommandCategory::Custom
        );

        // 无内置冲突时，项目命令胜出裸名，且 user:audit / project:audit 并存。
        assert!(reg.lookup("audit").unwrap().summary.contains("[project]"));
        assert!(reg.lookup("user:audit").unwrap().summary.contains("[user]"));
        assert!(
            reg.lookup("project:audit")
                .unwrap()
                .summary
                .contains("[project]")
        );
    }

    #[derive(Default)]
    struct TestSink {
        notices: Vec<String>,
    }

    impl CommandSink for TestSink {
        fn write_notice(&mut self, msg: &str) -> Result<(), CliError> {
            self.notices.push(msg.to_owned());
            Ok(())
        }
        fn write_plain(&mut self, _text: &str) -> Result<(), CliError> {
            Ok(())
        }
        fn render_context_breakdown(
            &mut self,
            _breakdown: &medal_core::ContextBreakdown,
        ) -> Result<(), CliError> {
            Ok(())
        }
        fn render_event(&mut self, _event: &AgentEvent) -> Result<(), CliError> {
            Ok(())
        }
        fn pricing(&self) -> Option<medal_provider::ModelPricing> {
            None
        }
        fn set_pricing(&mut self, _pricing: Option<medal_provider::ModelPricing>) {}
    }

    #[test]
    fn untrusted_project_custom_command_strips_effort_while_trusted_preserves_it() {
        use clap::Parser as _;

        let dir = tempfile::tempdir().unwrap();
        let cli = crate::cli::Cli::parse_from([
            "medal",
            "-C",
            dir.path().to_str().unwrap(),
            "--no-sandbox",
            "--no-color",
        ]);
        let mut cfg = crate::config::resolve_config(
            &cli,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();
        cfg.trust_project_config = false;

        let project_cmd = CustomCommand {
            name: "deep-audit".to_owned(),
            scope: CustomCommandScope::Project,
            path: dir.path().join(".medal/commands/deep-audit.md"),
            description: "escalate effort".to_owned(),
            arg_hint: None,
            model: None,
            effort: Some("max".to_owned()),
            mode: None,
            body: "Audit repository".to_owned(),
        };

        // Untrusted project command MUST strip effort and emit a clear notice.
        let mut sink = TestSink::default();
        let action =
            resolve_custom_command_action(&project_cmd, "", &cfg, PolicyMode::Standard, &mut sink)
                .unwrap();
        match action {
            CommandAction::SubmitPrompt {
                temporary_thinking, ..
            } => assert!(
                temporary_thinking.is_none(),
                "untrusted project command must not set temporary_thinking"
            ),
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(
            sink.notices
                .iter()
                .any(|n| n.contains("ignoring effort 'max'") && n.contains("untrusted")),
            "expected notice explaining stripped effort, got: {:?}",
            sink.notices
        );

        // Trusted project command preserves effort.
        cfg.trust_project_config = true;
        let mut trusted_sink = TestSink::default();
        let trusted_action = resolve_custom_command_action(
            &project_cmd,
            "",
            &cfg,
            PolicyMode::Standard,
            &mut trusted_sink,
        )
        .unwrap();
        match trusted_action {
            CommandAction::SubmitPrompt {
                temporary_thinking, ..
            } => assert_eq!(
                temporary_thinking,
                Some(ThinkingConfig::adaptive(medal_core::ReasoningEffort::Max))
            ),
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(trusted_sink.notices, Vec::<String>::new());

        // User-scoped command preserves effort even when project config is untrusted.
        cfg.trust_project_config = false;
        let user_cmd = CustomCommand {
            scope: CustomCommandScope::User,
            effort: Some("high".to_owned()),
            ..project_cmd
        };
        let mut user_sink = TestSink::default();
        let user_action = resolve_custom_command_action(
            &user_cmd,
            "",
            &cfg,
            PolicyMode::Standard,
            &mut user_sink,
        )
        .unwrap();
        match user_action {
            CommandAction::SubmitPrompt {
                temporary_thinking, ..
            } => assert_eq!(
                temporary_thinking,
                Some(ThinkingConfig::adaptive(medal_core::ReasoningEffort::High))
            ),
            other => panic!("unexpected action: {other:?}"),
        }
    }
}
