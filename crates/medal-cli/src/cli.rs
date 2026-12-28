//! 基于 `clap` Derive 的命令行参数、子命令与环境变量绑定定义。

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use medal_core::ReasoningEffort;
use medal_protocol::PolicyMode;

/// CLI 可选的安全策略模式枚举（对应 [`PolicyMode`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PolicyModeArg {
    /// 标准模式：严格执行策略链与人工确认弹窗。
    Standard,
    /// 自动编辑模式：工作区内文件读写自动放行，Shell 与高危能力仍需确认。
    AutoEdit,
    /// 跳过人工弹窗模式：自动放行 `Ask`，但严格保留 `Deny` 与 `HardDeny`。
    BypassApprovals,
    /// 全量 Bypass 模式：跳过 `Ask` 与软 `Deny`，仅保留不可绕过的 `HardDeny` 红线。
    DangerouslyBypassAll,
}

impl From<PolicyModeArg> for PolicyMode {
    fn from(arg: PolicyModeArg) -> Self {
        match arg {
            PolicyModeArg::Standard => Self::Standard,
            PolicyModeArg::AutoEdit => Self::AutoEdit,
            PolicyModeArg::BypassApprovals => Self::BypassApprovals,
            PolicyModeArg::DangerouslyBypassAll => Self::DangerouslyBypassAll,
        }
    }
}

/// CLI 可选的推理深度档位（对应 [`ReasoningEffort`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EffortArg {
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

impl From<EffortArg> for ReasoningEffort {
    fn from(arg: EffortArg) -> Self {
        match arg {
            EffortArg::Low => Self::Low,
            EffortArg::Medium => Self::Medium,
            EffortArg::High => Self::High,
            EffortArg::Xhigh => Self::XHigh,
            EffortArg::Max => Self::Max,
        }
    }
}

/// `medal` — 可扩展 Rust AI Agent Harness 终端入口。
#[derive(Debug, Clone, Parser)]
#[command(
    name = "medal",
    version,
    about = "Extensible Rust AI Agent Harness (Core Library + Coding CLI)"
)]
pub struct Cli {
    /// 绑定沙箱与代码工具的工作区根目录。
    #[arg(long, global = true, default_value = ".")]
    pub workspace: PathBuf,

    /// 显式指定配置文件路径（覆盖默认 `~/.medal/config.toml` 与 `.medal.toml`）。
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// 本次运行信任工作区 .medal.toml（可更改服务地址、凭据来源与执行权限）。
    #[arg(long, global = true, conflicts_with = "config")]
    pub trust_project_config: bool,

    /// 模型提供商标识（例如 `anthropic`、`openai`、`deepseek`、`openrouter`）。
    #[arg(long, global = true, env = "MEDAL_PROVIDER")]
    pub provider: Option<String>,

    /// 目标模型 ID（例如 `claude-sonnet-5-6`、`gpt-6.3-astra`、`deepseek-flash`）。
    #[arg(long, global = true, env = "MEDAL_MODEL")]
    pub model: Option<String>,

    /// 覆盖厂商 API Base URL（可用于自建网关、OpenRouter 或本地 Ollama / vLLM）。
    #[arg(long, global = true, env = "MEDAL_BASE_URL")]
    pub base_url: Option<String>,

    /// 初始会话权限策略模式。
    #[arg(long, global = true, value_enum)]
    pub mode: Option<PolicyModeArg>,

    /// 推理/思考强度档位。
    #[arg(long, global = true, value_enum)]
    pub effort: Option<EffortArg>,

    /// 禁用 OS 级进程沙箱（仍保留 `WorkspacePathGuard` 路径边界防逃逸检查）。
    #[arg(long, global = true)]
    pub no_sandbox: bool,

    /// 覆盖 JSONL 会话日志存放目录（默认 `~/.medal/sessions`）。
    #[arg(long, global = true)]
    pub session_dir: Option<PathBuf>,

    /// 按会话 UUID 恢复已有历史会话。
    #[arg(long, global = true)]
    pub resume: Option<String>,

    /// 配合 `--resume` 使用，从指定历史 `EntryId` 分叉出新分支继续对话。
    #[arg(long, global = true)]
    pub fork: Option<String>,

    /// 禁用 ANSI 彩色终端输出（同样尊重标准 `NO_COLOR` 环境变量）。
    #[arg(long, global = true)]
    pub no_color: bool,

    /// 诊断日志级别（遵循 `tracing_subscriber::EnvFilter` 语法，默认 `warn`）。
    #[arg(long, global = true, env = "MEDAL_LOG", default_value = "warn")]
    pub log_level: String,

    /// 可选子命令；省略时默认启动交互式流式 REPL。
    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

/// `medal` 支持的子命令集合。
#[derive(Debug, Clone, Subcommand)]
pub enum CliCommand {
    /// 非交互单次执行一个任务提示并输出结果。
    Run {
        /// 提示词内容（支持多词拼接）。
        #[arg(required = true)]
        prompt: Vec<String>,
        /// 在脚本/自动化场景中自动放行触发审批的工具（仍受 `Deny` 与 `HardDeny` 约束）。
        #[arg(long)]
        auto_approve: bool,
    },
    /// 查看或检查本地持久化的历史会话。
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
}

/// `medal sessions` 支持的子动作。
#[derive(Debug, Clone, Subcommand)]
pub enum SessionsAction {
    /// 按最近活跃时间倒序列出所有持久化会话。
    List,
    /// 查看指定会话的摘要信息与活跃分支条目节点 ID（便于 `--fork`）。
    Show {
        /// 会话 UUID。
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
    /// 从 `https://models.dev/api.json` 拉取最新模型目录并原子写入本地磁盘缓存。
    Sync,
}
