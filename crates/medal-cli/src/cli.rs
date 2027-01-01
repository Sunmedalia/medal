//! 基于 `clap` Derive 的命令行参数、子命令与环境变量绑定定义（兼容 Claude Code 与 Codex CLI 习惯）。

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use medal_core::{ReasoningEffort, ThinkingConfig};
use medal_protocol::PolicyMode;

/// CLI 可选的安全策略模式枚举（对应 [`PolicyMode`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PolicyModeArg {
    /// 标准模式：严格执行策略链与人工确认弹窗。
    Standard,
    /// 只读规划模式：仅放行文件读取与代码搜索，阻断写操作、Shell、网络、MCP 与子代理。
    Plan,
    /// 自动编辑模式：工作区内文件读写自动放行，Shell 与高危能力仍需确认。
    AutoEdit,
    /// 沙箱内自动审批模式（`auto`，兼容 `bypass-approvals`）：自动放行 `Ask`，严格保留 `Deny` 与 `HardDeny`。
    #[value(name = "auto", alias = "bypass-approvals", alias = "full-auto")]
    BypassApprovals,
    /// 真 YOLO 模式（`yolo`，对标 Codex `--yolo`）：跳过 `Ask` 与软 `Deny` 且关闭 OS 进程沙箱（保留内核级 `HardDeny`）。
    #[value(
        name = "yolo",
        alias = "bypass-all",
        alias = "dangerously-bypass-all",
        alias = "dangerously-bypass-approvals-and-sandbox"
    )]
    Yolo,
}

impl From<PolicyModeArg> for PolicyMode {
    fn from(arg: PolicyModeArg) -> Self {
        match arg {
            PolicyModeArg::Standard => Self::Standard,
            PolicyModeArg::Plan => Self::Plan,
            PolicyModeArg::AutoEdit => Self::AutoEdit,
            PolicyModeArg::BypassApprovals => Self::BypassApprovals,
            PolicyModeArg::Yolo => Self::Yolo,
        }
    }
}

/// CLI 可选的推理深度档位（对应 [`ThinkingConfig`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EffortArg {
    /// 关闭思考/推理（对应 [`ThinkingConfig::disabled`]）。
    Off,
    /// 低强度思考（低延迟优先）。
    Low,
    /// 中等强度思考（默认平衡档）。
    Medium,
    /// 高强度思考。
    High,
    /// 超高强度思考。
    Xhigh,
    /// 最大深度思考。
    Max,
}

impl From<EffortArg> for ThinkingConfig {
    fn from(arg: EffortArg) -> Self {
        match arg {
            EffortArg::Off => Self::disabled(),
            EffortArg::Low => Self::adaptive(ReasoningEffort::Low),
            EffortArg::Medium => Self::adaptive(ReasoningEffort::Medium),
            EffortArg::High => Self::adaptive(ReasoningEffort::High),
            EffortArg::Xhigh => Self::adaptive(ReasoningEffort::XHigh),
            EffortArg::Max => Self::adaptive(ReasoningEffort::Max),
        }
    }
}

/// CLI 可选沙箱运行档位（对标 Codex CLI `--sandbox`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SandboxModeArg {
    /// 默认沙箱：OS 进程沙箱开启，允许工作区内写文件。
    WorkspaceWrite,
    /// 只读规划沙箱：OS 进程沙箱开启且策略强制只读（`Plan` 模式）。
    ReadOnly,
    /// 禁用 OS 沙箱（等价于 `--no-sandbox`，仍保留路径防逃逸检查）。
    DangerFullAccess,
}

/// 非交互脚本输出格式（对标 Claude Code `--output-format` 与 Codex CLI `--json`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputFormatArg {
    /// 人类可读的流式终端渲染文本。
    #[default]
    Text,
    /// 执行结束后输出单条包含摘要、Token 与预估费用的 JSON 对象。
    Json,
    /// 每条 [`medal_protocol::AgentEvent`] 实时输出一行 NDJSON。
    StreamJson,
}

/// `medal` — 可扩展 Rust AI Agent Harness 终端入口。
#[derive(Debug, Clone, Parser)]
#[allow(clippy::struct_excessive_bools)]
#[command(
    name = "medal",
    version,
    about = "Extensible Rust AI Agent Harness (Core Library + Coding CLI)"
)]
pub struct Cli {
    /// 绑定沙箱与代码工具的工作区根目录（兼容 `-C` / `--cd`）。
    #[arg(
        long,
        short = 'C',
        visible_alias = "cd",
        global = true,
        default_value = "."
    )]
    pub workspace: PathBuf,

    /// 显式指定配置文件路径（覆盖默认 `~/.medal/config.toml` 与 `.medal.toml`）。
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// 本次运行信任工作区 `.medal.toml` 与项目命令提权覆盖。
    #[arg(long, global = true, conflicts_with = "config")]
    pub trust_project_config: bool,

    /// 模型提供商标识（例如 `anthropic`、`openai`、`deepseek`、`openrouter`；也支持 `MEDAL_PROVIDER` 环境变量）。
    #[arg(long, global = true)]
    pub provider: Option<String>,

    /// 目标模型 ID（例如 `claude-sonnet-5-6`、`gpt-6.3-astra`、`deepseek-flash`；也支持 `MEDAL_MODEL` 环境变量）。
    #[arg(long, short = 'm', global = true)]
    pub model: Option<String>,

    /// 覆盖 API 地址。OpenAI 兼容网关的裸地址自动补 `/v1`，显式路径保持不变。
    #[arg(long, global = true, env = "MEDAL_BASE_URL")]
    pub base_url: Option<String>,

    /// 初始会话权限策略模式（兼容 `--permission-mode`）。
    #[arg(long, visible_alias = "permission-mode", global = true, value_enum)]
    pub mode: Option<PolicyModeArg>,

    /// Delegate policy Ask decisions to a configured reviewer (human disables delegation).
    #[arg(long, global = true)]
    pub approver: Option<String>,

    /// 推理/思考强度档位。
    #[arg(long, global = true, value_enum)]
    pub effort: Option<EffortArg>,

    /// 声明式沙箱策略模式（与 `--no-sandbox` 互斥）。
    #[arg(long, global = true, value_enum, conflicts_with = "no_sandbox")]
    pub sandbox: Option<SandboxModeArg>,

    /// 禁用 OS 级进程沙箱（仍保留 `WorkspacePathGuard` 路径边界防逃逸检查）。
    #[arg(long, global = true)]
    pub no_sandbox: bool,

    /// Codex 风格安全全自动预设：保留 OS 沙箱并启用 `BypassApprovals`。
    #[arg(long, global = true)]
    pub full_auto: bool,

    /// Codex 风格真 YOLO 预设：关闭 OS 进程沙箱并跳过人工确认与软拒绝（`PolicyMode::Yolo`，仍保留内核级 `HardDeny` 红线）。
    #[arg(
        long,
        visible_alias = "dangerously-bypass-approvals-and-sandbox",
        alias = "dangerously-skip-permissions",
        global = true
    )]
    pub yolo: bool,

    /// Claude 风格非交互打印模式：执行单轮提示词后退出（支持管道输入）。
    #[arg(short = 'p', long, global = true)]
    pub print: bool,

    /// 继续当前工作区最近一次历史会话（与 `--resume` 互斥）。
    #[arg(
        short = 'c',
        long = "continue",
        global = true,
        conflicts_with = "resume"
    )]
    pub continue_session: bool,

    /// 覆盖 JSONL 会话日志存放目录（默认 `~/.medal/sessions`）。
    #[arg(long, global = true)]
    pub session_dir: Option<PathBuf>,

    /// 按会话 UUID（或唯一前缀）恢复已有历史会话。
    #[arg(short = 'r', long, global = true)]
    pub resume: Option<String>,

    /// 配合 `--resume` 或 `-c` 使用，从指定历史 `EntryId`（或唯一前缀）分叉继续对话。
    #[arg(long, global = true)]
    pub fork: Option<String>,

    /// 非交互输出格式（`text`、`json` 或 `stream-json`）。
    #[arg(long, global = true, value_enum, default_value_t = OutputFormatArg::Text)]
    pub output_format: OutputFormatArg,

    /// 将最后一条助手正文响应写入指定文件（对标 Codex CLI `-o`）。
    #[arg(short = 'o', long, global = true)]
    pub output_last_message: Option<PathBuf>,

    /// 覆盖单轮 Turn 允许的最大推理-工具迭代步数（`0` 表示无步数上限，默认无限制）。
    #[arg(long = "max-turn-steps", visible_alias = "max-turns", global = true)]
    pub max_turns: Option<usize>,

    /// 覆盖默认系统提示词文本。
    #[arg(long, global = true)]
    pub system_prompt: Option<String>,

    /// 在系统提示词末尾追加附加指令文本。
    #[arg(long, global = true)]
    pub append_system_prompt: Option<String>,

    /// 禁用项目指令/记忆文件自动发现（`MEDAL.md` / `AGENTS.md` / `CLAUDE.md`）。
    #[arg(long, global = true)]
    pub no_memory: bool,

    /// 禁用跨生态 Agent Skills 自动发现（`.medal/skills` / `.claude/skills` / `.agents/skills`）。
    #[arg(long, global = true)]
    pub no_skills: bool,

    /// 使用纯内存临时会话存储，不写入磁盘 JSONL（对标 Codex CLI `--ephemeral`）。
    #[arg(long, global = true)]
    pub ephemeral: bool,

    /// 禁用 ANSI 彩色终端输出（同样尊重标准 `NO_COLOR` 环境变量）。
    #[arg(long, global = true)]
    pub no_color: bool,

    /// 默认以 `/fullscreen` 交互式全屏工作区启动 TUI。
    #[arg(long, global = true, conflicts_with = "no_tui")]
    pub fullscreen: bool,

    /// 禁用富终端 TUI，回退到经典流式 `rustyline` REPL。
    #[arg(long, global = true)]
    pub no_tui: bool,

    /// 诊断日志级别（遵循 `tracing_subscriber::EnvFilter` 语法，默认 `warn`）。
    #[arg(long, global = true, env = "MEDAL_LOG", default_value = "warn")]
    pub log_level: String,

    /// 可选位置提示词；配合 `-p` 执行无头单次运行，否则带初始提示进入交互式 REPL。
    #[arg(value_name = "PROMPT")]
    pub prompt: Vec<String>,

    /// 可选子命令；省略时默认启动交互式富终端 TUI（或配合 `--no-tui` 启动流式 REPL）。
    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

impl Cli {
    pub(crate) const fn is_session_execution(&self) -> bool {
        matches!(
            self.command,
            None | Some(
                CliCommand::Run { .. }
                    | CliCommand::Exec { .. }
                    | CliCommand::Review { .. }
                    | CliCommand::Resume { .. }
            )
        )
    }

    /// 判断本次调用是否会启动交互式富终端 TUI（供入口路由与日志防污染重定向共用）。
    pub fn will_use_tui(&self) -> bool {
        use std::io::IsTerminal;
        if self.no_tui
            || self.print
            || !std::io::stdin().is_terminal()
            || !std::io::stdout().is_terminal()
        {
            return false;
        }
        matches!(
            self.command,
            None | Some(
                CliCommand::Resume {
                    session: Some(_),
                    ..
                } | CliCommand::Resume { last: true, .. }
            )
        )
    }
}

/// `medal` 支持的子命令集合。
#[derive(Debug, Clone, Subcommand)]
pub enum CliCommand {
    /// 非交互无头执行任务（对标 Codex CLI `exec`，自动读取管道标准输入）。
    Exec {
        /// 提示词内容（支持多词拼接；若省略则读取标准输入）。
        prompt: Vec<String>,
        /// 自动放行触发人工审批的工具（仍受 `Deny` 与 `HardDeny` 约束）。
        #[arg(long)]
        auto_approve: bool,
    },
    /// 非交互单次执行一个任务提示并输出结果（向后兼容旧版脚本）。
    Run {
        /// 提示词内容（支持多词拼接）。
        #[arg(required = true)]
        prompt: Vec<String>,
        /// 在脚本/自动化场景中自动放行触发审批的工具（仍受 `Deny` 与 `HardDeny` 约束）。
        #[arg(long)]
        auto_approve: bool,
    },
    /// 恢复历史会话（支持 `--last` 快速恢复最近会话）。
    Resume {
        /// 目标会话 UUID 或唯一前缀（省略且未传 `--last` 时列出最近会话）。
        session: Option<String>,
        /// 自动恢复最近一次会话（默认按当前工作区匹配，加 `--all` 则全局最近）。
        #[arg(long)]
        last: bool,
        /// 跨所有工作区搜索最近会话。
        #[arg(long)]
        all: bool,
        /// 恢复后立即提交的可选初始提示词。
        #[arg(long = "prompt")]
        initial_prompt: Option<String>,
    },
    /// 在只读 `Plan` 模式下对工作区变更执行结构化代码审查（对标 Codex CLI `review`）。
    Review {
        /// 审查当前未提交变更（工作区与暂存区）。
        #[arg(long)]
        uncommitted: bool,
        /// 审查相对于指定 Git 基线分支/引用的改动（例如 `main`）。
        #[arg(long, conflicts_with_all = ["uncommitted", "commit"])]
        base: Option<String>,
        /// 审查指定 Commit SHA 的改动。
        #[arg(long, conflicts_with_all = ["uncommitted", "base"])]
        commit: Option<String>,
        /// 额外追加的代码审查指令或重点关注方向。
        instructions: Vec<String>,
    },
    /// 查看、重命名、导出或删除本地持久化会话。
    Sessions {
        /// 会话管理子动作（省略时默认执行 `list`）。
        #[command(subcommand)]
        action: Option<SessionsAction>,
    },
    /// 查询内置及 `models.dev` 同步的模型目录与定价元数据，或触发本地缓存刷新。
    Models {
        /// 模型目录子动作（省略时默认执行 `list`）。
        #[command(subcommand)]
        action: Option<ModelsAction>,
    },
    /// 查看合并后的有效运行配置及路径来源。
    Config {
        /// 配置管理子动作（省略时默认执行 `show`）。
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// 查看、校验、测试或添加外部 Agent 委托审批器配置。
    Approver {
        /// 审批器管理子动作（省略时默认执行 `list`）。
        #[command(subcommand)]
        action: Option<ApproverAction>,
    },
    /// 查看已发现的用户级与项目级 Agent Skills（`.medal/skills`、`.claude/skills`、`.agents/skills`）。
    Skills {
        /// Skills 管理子动作（省略时默认执行 `list`）。
        #[command(subcommand)]
        action: Option<SkillsAction>,
    },
    /// 检查当前运行环境、OS 沙箱、凭据、目录缓存与 Git 仓库健康状态。
    Doctor,
    /// 检查当前平台的 OS 沙箱后端状态，或在 Linux 上免 `apt` 安装托管静态 `medal-bwrap`。
    Sandbox {
        /// 沙箱管理子动作（省略时默认执行 `status`）。
        #[command(subcommand)]
        action: Option<SandboxAction>,
    },
    /// 检查并自动升级 `medal` 到指定或最新 GitHub Release（内置 SHA-256 校验与原子替换）。
    Update {
        /// 仅检查是否有新版本可用，不下载或替换当前二进制。
        #[arg(long)]
        check: bool,
        /// 目标 Release 标签（默认 `latest`，例如 `v0.0.4`）。
        #[arg(long, env = "MEDAL_VERSION", default_value = "latest")]
        version: String,
        /// GitHub 仓库（格式 `<owner>/<repo>`，默认 `Sunmedalia/medal`）。
        #[arg(long, env = "MEDAL_REPO", default_value = "Sunmedalia/medal")]
        repo: String,
    },
}

/// `medal sandbox` 支持的子动作。
#[derive(Debug, Clone, Subcommand)]
pub enum SandboxAction {
    /// 查看当前平台的 OS 沙箱后端、路径来源与运行健康状态。
    Status,
    /// 在 Linux 上下载并校验 GitHub Release 托管的静态 `medal-bwrap`（macOS 无需下载）。
    Install {
        /// 目标 Release 标签（默认 `latest`，例如 `v0.0.3`）。
        #[arg(long, env = "MEDAL_VERSION", default_value = "latest")]
        version: String,
        /// 目标安装目录（默认 `~/.medal/bin`）。
        #[arg(long)]
        dir: Option<PathBuf>,
        /// GitHub 仓库（格式 `<owner>/<repo>`，默认 `Sunmedalia/medal`）。
        #[arg(long, env = "MEDAL_REPO", default_value = "Sunmedalia/medal")]
        repo: String,
        /// 即使目标位置已存在可执行文件也重新下载覆盖。
        #[arg(long)]
        force: bool,
    },
}

/// `medal sessions` 支持的子动作。
#[derive(Debug, Clone, Subcommand)]
pub enum SessionsAction {
    /// 按最近活跃时间倒序列出持久化会话。
    List {
        /// 显示全部工作区的会话（默认优先展示并过滤当前工作区；未知工作区历史日志也会保留）。
        #[arg(long)]
        all: bool,
        /// 最多展示条数。
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// 查看指定会话的摘要信息与活跃分支条目节点 ID（便于 `--fork`）。
    Show {
        /// 会话 UUID 或唯一前缀。
        session_id: String,
    },
    /// 重命名指定会话的人类可读标题。
    Rename {
        /// 会话 UUID 或唯一前缀。
        session_id: String,
        /// 新标题文本。
        #[arg(required = true)]
        title: Vec<String>,
    },
    /// 将指定会话的活跃分支导出为 Markdown 或 JSON 文件。
    Export {
        /// 会话 UUID 或唯一前缀。
        session_id: String,
        /// 输出文件路径（省略时打印到标准输出）。
        #[arg(long)]
        output: Option<PathBuf>,
        /// 以 JSON 结构导出全部活跃分支节点而非 Markdown。
        #[arg(long)]
        json: bool,
    },
    /// 永久删除指定会话的本地 JSONL 日志文件。
    Delete {
        /// 会话 UUID 或唯一前缀。
        session_id: String,
    },
}

/// `medal models` 支持的子动作。
#[derive(Debug, Clone, Subcommand)]
pub enum ModelsAction {
    /// 列出当前合并目录中的模型、线协议、上下文窗口与单价。
    List {
        /// 可选按提供商标识过滤（例如 `anthropic`、`openai`、`deepseek`）。
        #[arg(long)]
        provider: Option<String>,
    },
    /// 查看单个模型的详细协议、能力、定价与默认压缩触发线。
    Show {
        /// 模型 ID（或 `provider/model`）。
        model_id: String,
    },
    /// 从 `https://models.dev/api.json` 拉取最新模型目录并原子写入本地磁盘缓存。
    Sync,
}

/// `medal config` 支持的子动作。
#[derive(Debug, Clone, Copy, Subcommand)]
pub enum ConfigAction {
    /// 脱敏打印合并后的有效运行配置及各层配置文件状态。
    Show,
    /// 打印全局/项目配置文件、缓存及会话存储路径。
    Path,
}

/// `medal approver` 支持的子动作。
#[derive(Debug, Clone, Subcommand)]
pub enum ApproverAction {
    /// 列出当前生效的审批器与已配置的命名审批器。
    List,
    /// 输出完整的 `[approval]` 配置规范、占位符规则与验证流程（供用户或 Agent 准确生成配置）。
    Schema,
    /// 校验并写入一个通用 `type = "cli"` 外部 Agent 审批器配置到用户配置（保留注释）。
    Add {
        /// 审批器名称（仅允许 ASCII 字母、数字、`_`、`-`、`.`，不能为 `human`）。
        name: String,
        /// 外部 Agent CLI 命令名（自动在工作区外 PATH 查找）或绝对路径。
        #[arg(long)]
        command: PathBuf,
        /// 传给目标 CLI 的参数（可重复多次；包含 `{system_prompt}` 时自动替换为内置审批提示词）。
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// 需要额外透传的环境变量名（可重复多次；`HOME` 与过滤后的 `PATH` 默认已安全传递）。
        #[arg(long = "pass-env")]
        pass_env: Vec<String>,
        /// 可选的额外审批指令文件路径（必须位于工作区与可写目录之外）。
        #[arg(long)]
        instructions_file: Option<PathBuf>,
        /// 保存后同时设为默认审批器（写入 `approval.provider = "<name>"`）。
        #[arg(long = "use")]
        set_default: bool,
        /// 仅校验并打印将生成的 TOML 片段，不修改磁盘文件。
        #[arg(long)]
        dry_run: bool,
    },
    /// 向已配置的审批器或 `--command` 指定的程序发送模拟审批请求。实际调用审批器，失败时返回非零退出码。
    Test {
        /// 已配置的审批器名称（省略且未传 `--command` 时测试当前生效审批器）。
        name: Option<String>,
        /// 直接测试未落盘的外部 CLI 命令（不修改配置文件）。
        #[arg(long)]
        command: Option<PathBuf>,
        /// 配合 `--command` 传入的参数列表（可重复多次，支持 `{system_prompt}`）。
        #[arg(long = "arg", allow_hyphen_values = true, requires = "command")]
        args: Vec<String>,
        /// 配合 `--command` 透传的环境变量名（可重复多次）。
        #[arg(long = "pass-env", requires = "command")]
        pass_env: Vec<String>,
        /// 配合 `--command` 附加的额外指令文件。
        #[arg(long, requires = "command")]
        instructions_file: Option<PathBuf>,
    },
    /// 从用户配置中移除指定命名审批器（若其为当前默认审批器则恢复为 `human`）。
    Remove {
        /// 要移除的审批器名称。
        name: String,
    },
}

/// `medal skills` 支持的子动作。
#[derive(Debug, Clone, Subcommand)]
pub enum SkillsAction {
    /// 列出已发现的全部 Agent Skills、作用域、可见性与附带文件统计。
    List,
    /// 查看单个 Skill 的元数据、目录路径、附带文件与正文预览。
    Show {
        /// 目标 Skill 名称。
        name: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn parses_positional_prompts_aliases_and_subcommands_cleanly() {
        use clap::CommandFactory;
        Cli::command().debug_assert();

        let bare = Cli::try_parse_from(["medal"]).unwrap();
        assert!(bare.command.is_none());
        assert_eq!(bare.prompt, Vec::<String>::new());

        let pos = Cli::try_parse_from(["medal", "fix", "failing", "tests"]).unwrap();
        assert!(pos.command.is_none());
        assert_eq!(pos.prompt, vec!["fix", "failing", "tests"]);

        let print_mode = Cli::try_parse_from([
            "medal",
            "-p",
            "--output-format",
            "stream-json",
            "-o",
            "out.txt",
            "summarize",
        ])
        .unwrap();
        assert!(print_mode.print);
        assert_eq!(print_mode.output_format, OutputFormatArg::StreamJson);
        assert_eq!(
            print_mode.output_last_message.as_deref(),
            Some(std::path::Path::new("out.txt"))
        );
        assert_eq!(print_mode.prompt, vec!["summarize"]);

        let run_compat =
            Cli::try_parse_from(["medal", "--model", "gpt-6.3-astra", "run", "hello"]).unwrap();
        assert_eq!(run_compat.model.as_deref(), Some("gpt-6.3-astra"));
        assert!(matches!(
            run_compat.command,
            Some(CliCommand::Run { ref prompt, auto_approve: false }) if prompt == &vec!["hello"]
        ));

        let exec_cmd = Cli::try_parse_from([
            "medal",
            "-C",
            "/tmp/repo",
            "--full-auto",
            "exec",
            "refactor",
        ])
        .unwrap();
        assert_eq!(exec_cmd.workspace, PathBuf::from("/tmp/repo"));
        assert!(exec_cmd.full_auto);
        assert!(matches!(
            exec_cmd.command,
            Some(CliCommand::Exec { ref prompt, .. }) if prompt == &vec!["refactor"]
        ));

        let resume_cmd = Cli::try_parse_from(["medal", "resume", "--last"]).unwrap();
        assert!(matches!(
            resume_cmd.command,
            Some(CliCommand::Resume {
                session: None,
                last: true,
                all: false,
                initial_prompt: None,
            })
        ));

        let review_cmd =
            Cli::try_parse_from(["medal", "review", "--base", "main", "focus", "security"])
                .unwrap();
        assert!(matches!(
            review_cmd.command,
            Some(CliCommand::Review {
                base: Some(ref b),
                ref instructions,
                ..
            }) if b == "main" && instructions == &vec!["focus", "security"]
        ));

        let yolo = Cli::try_parse_from(["medal", "--yolo", "--permission-mode", "plan"]).unwrap();
        assert!(yolo.yolo);
        assert_eq!(yolo.mode, Some(PolicyModeArg::Plan));

        let codex_yolo =
            Cli::try_parse_from(["medal", "--dangerously-bypass-approvals-and-sandbox"]).unwrap();
        assert!(codex_yolo.yolo);

        let claude_yolo = Cli::try_parse_from(["medal", "--dangerously-skip-permissions"]).unwrap();
        assert!(claude_yolo.yolo);

        let legacy_yolo_mode =
            Cli::try_parse_from(["medal", "--mode", "dangerously-bypass-all"]).unwrap();
        assert_eq!(legacy_yolo_mode.mode, Some(PolicyModeArg::Yolo));

        let legacy_bypass = Cli::try_parse_from(["medal", "--mode", "bypass-approvals"]).unwrap();
        assert_eq!(legacy_bypass.mode, Some(PolicyModeArg::BypassApprovals));

        let cont = Cli::try_parse_from(["medal", "-c"]).unwrap();
        assert!(cont.continue_session);
        assert!(!cont.no_tui);

        let effort_off =
            Cli::try_parse_from(["medal", "--effort", "off", "--max-turn-steps", "0"]).unwrap();
        assert_eq!(effort_off.effort, Some(EffortArg::Off));
        assert_eq!(
            ThinkingConfig::from(EffortArg::Off),
            ThinkingConfig::disabled()
        );
        assert_eq!(effort_off.max_turns, Some(0));

        let legacy_max_turns = Cli::try_parse_from(["medal", "--max-turns", "12"]).unwrap();
        assert_eq!(legacy_max_turns.max_turns, Some(12));

        let no_tui = Cli::try_parse_from(["medal", "--no-tui", "hello"]).unwrap();
        assert!(no_tui.no_tui);
        assert!(!no_tui.will_use_tui());

        let print_cli = Cli::try_parse_from(["medal", "-p", "hi"]).unwrap();
        assert!(!print_cli.will_use_tui());

        let doc_cli = Cli::try_parse_from(["medal", "doctor"]).unwrap();
        assert!(!doc_cli.will_use_tui());

        assert!(Cli::try_parse_from(["medal", "-c", "-r", "abc"]).is_err());
        assert!(Cli::try_parse_from(["medal", "--no-sandbox", "--sandbox", "read-only"]).is_err());
    }

    #[test]
    fn parses_sandbox_subcommands_cleanly() {
        let sbx_default = Cli::try_parse_from(["medal", "sandbox"]).unwrap();
        assert!(!sbx_default.will_use_tui());
        assert!(matches!(
            sbx_default.command,
            Some(CliCommand::Sandbox { action: None })
        ));

        let sbx_install = Cli::try_parse_from([
            "medal",
            "sandbox",
            "install",
            "--version",
            "v0.0.3",
            "--dir",
            "/tmp/bin",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            sbx_install.command,
            Some(CliCommand::Sandbox {
                action: Some(SandboxAction::Install {
                    ref version,
                    dir: Some(ref dir),
                    force: true,
                    ..
                })
            }) if version == "v0.0.3" && dir == PathBuf::from("/tmp/bin").as_path()
        ));

        let upd_check = Cli::try_parse_from(["medal", "update", "--check"]).unwrap();
        assert!(!upd_check.will_use_tui());
        assert!(matches!(
            upd_check.command,
            Some(CliCommand::Update {
                check: true,
                ref version,
                ..
            }) if version == "latest"
        ));

        let upd_ver = Cli::try_parse_from(["medal", "update", "--version", "v0.0.4"]).unwrap();
        assert!(matches!(
            upd_ver.command,
            Some(CliCommand::Update {
                check: false,
                ref version,
                ..
            }) if version == "v0.0.4"
        ));

        let no_skills = Cli::try_parse_from(["medal", "--no-skills", "skills"]).unwrap();
        assert!(no_skills.no_skills);
        assert!(matches!(
            no_skills.command,
            Some(CliCommand::Skills { action: None })
        ));

        let show_skill =
            Cli::try_parse_from(["medal", "skills", "show", "pdf-processing"]).unwrap();
        assert!(matches!(
            show_skill.command,
            Some(CliCommand::Skills {
                action: Some(SkillsAction::Show { ref name })
            }) if name == "pdf-processing"
        ));
    }
}

#[test]
fn approver_accepts_literal_arguments() {
    let parsed = Cli::try_parse_from([
        "medal",
        "approver",
        "add",
        "my-cli",
        "--command",
        "sh",
        "--arg",
        "--print",
        "--arg",
        "",
        "--use",
    ])
    .unwrap();
    assert!(matches!(
        parsed.command,
        Some(CliCommand::Approver {
            action: Some(crate::cli::ApproverAction::Add {
                ref name,
                ref args,
                set_default: true,
                ..
            })
        }) if name == "my-cli" && args == &["--print", ""]
    ));
}
