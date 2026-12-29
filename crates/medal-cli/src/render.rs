//! 终端流式输出渲染器：分节展示 Thinking、正文、工具执行进度、审批提示、上下文占比与费用账单。

use std::io::Write;

use medal_core::{ContextBreakdown, ThinkingMode};
use medal_protocol::{AgentEvent, PolicyMode, StopReason, TokenUsage};
use medal_provider::ModelPricing;
use serde_json::Value;

use crate::config::ResolvedConfig;
use crate::error::CliError;

/// 终端 ANSI 配色主题（受 `--no-color`、`NO_COLOR` 与 TTY 检测控制）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// 是否允许输出 ANSI 转义色码。
    pub use_color: bool,
}

impl Theme {
    const RESET: &str = "\x1b[0m";
    const DIM: &str = "\x1b[2m";
    const BOLD: &str = "\x1b[1m";
    const CYAN: &str = "\x1b[36m";
    const GREEN: &str = "\x1b[32m";
    const YELLOW: &str = "\x1b[33m";
    const RED: &str = "\x1b[31m";

    /// 创建主题实例。
    pub const fn new(use_color: bool) -> Self {
        Self { use_color }
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.use_color {
            format!("{code}{text}{}", Self::RESET)
        } else {
            text.to_owned()
        }
    }

    /// 弱化灰字（用于思考过程、辅助提示与分隔线）。
    pub fn dim(self, text: &str) -> String {
        self.paint(Self::DIM, text)
    }

    /// 加粗高亮文本。
    pub fn bold(self, text: &str) -> String {
        self.paint(Self::BOLD, text)
    }

    /// 青色状态标签（工具调用、上下文压缩、策略模式切换）。
    pub fn cyan(self, text: &str) -> String {
        self.paint(Self::CYAN, text)
    }

    /// 绿色成功标识。
    pub fn green(self, text: &str) -> String {
        self.paint(Self::GREEN, text)
    }

    /// 黄色告警与人工确认提示。
    pub fn yellow(self, text: &str) -> String {
        self.paint(Self::YELLOW, text)
    }

    /// 红色错误与工具失败标识。
    pub fn red(self, text: &str) -> String {
        self.paint(Self::RED, text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderSection {
    Idle,
    Thinking,
    Text,
}

/// 前端无关的命令与事件输出抽象（由经典 [`TerminalRenderer`] 与富终端 TUI 共同实现）。
pub trait CommandSink {
    /// 渲染一条普通提示信息。
    fn write_notice(&mut self, msg: &str) -> Result<(), CliError>;
    /// 渲染一段多行纯文本报表。
    fn write_plain(&mut self, text: &str) -> Result<(), CliError>;
    /// 渲染当前上下文预算占用详情。
    fn render_context_breakdown(&mut self, breakdown: &ContextBreakdown) -> Result<(), CliError>;
    /// 渲染单条下行 [`AgentEvent`]。
    fn render_event(&mut self, event: &AgentEvent) -> Result<(), CliError>;
    /// 返回当前绑定的模型定价元数据。
    fn pricing(&self) -> Option<ModelPricing>;
    /// 在热切换模型后更新定价估算器。
    fn set_pricing(&mut self, pricing: Option<ModelPricing>);
}

/// 将 [`AgentEvent`] 流渲染到任意实现 [`Write`] 的输出终端（便于 REPL、单次模式与测试复用）。
pub struct TerminalRenderer<W: Write> {
    out: W,
    theme: Theme,
    section: RenderSection,
    pricing: Option<ModelPricing>,
    total_session_usage: TokenUsage,
}

impl<W: Write> std::fmt::Debug for TerminalRenderer<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalRenderer")
            .field("theme", &self.theme)
            .field("section", &self.section)
            .field("pricing", &self.pricing)
            .field("total_session_usage", &self.total_session_usage)
            .finish_non_exhaustive()
    }
}

impl<W: Write> TerminalRenderer<W> {
    /// 构造终端事件渲染器。
    pub const fn new(out: W, theme: Theme, pricing: Option<ModelPricing>) -> Self {
        Self {
            out,
            theme,
            section: RenderSection::Idle,
            pricing,
            total_session_usage: TokenUsage {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
        }
    }

    /// 返回当前会话累计的 Token 统计。
    pub const fn total_session_usage(&self) -> TokenUsage {
        self.total_session_usage
    }

    /// 返回内嵌的定价元数据。
    pub const fn pricing(&self) -> Option<ModelPricing> {
        self.pricing
    }

    /// 热切换模型后更新当前定价估算器。
    pub const fn set_pricing(&mut self, pricing: Option<ModelPricing>) {
        self.pricing = pricing;
    }

    /// 返回底层主题。
    pub const fn theme(&self) -> Theme {
        self.theme
    }

    /// 输出交互式 REPL 启动欢迎横幅。
    pub fn print_banner(
        &mut self,
        cfg: &ResolvedConfig,
        session_id: medal_protocol::SessionId,
        custom_command_count: usize,
    ) -> Result<(), CliError> {
        let thinking_desc = match cfg.thinking.mode {
            ThinkingMode::Disabled => "disabled".to_owned(),
            ThinkingMode::Adaptive { .. } => cfg.thinking.effort.map_or_else(
                || "adaptive".to_owned(),
                |e| format!("adaptive({})", e.as_str()),
            ),
            ThinkingMode::Budget { budget_tokens } => format!("budget({budget_tokens})"),
        };
        let sandbox_str = if cfg.sandbox_enabled { "on" } else { "off" };
        writeln!(
            self.out,
            "{}  model={} ({:?}) | thinking={} | mode={} | sandbox={}",
            self.theme.bold("medal"),
            self.theme.cyan(&cfg.model_id),
            cfg.catalog_entry.protocol,
            thinking_desc,
            format_policy_mode(cfg.policy_mode),
            sandbox_str
        )?;
        writeln!(
            self.out,
            "{}",
            self.theme.dim(&format!(
                "workspace={} | session={} | memory={} | commands={}+{} | /help for commands",
                cfg.workspace_root.display(),
                session_id,
                cfg.memory_files.len(),
                crate::commands::builtin::builtin_command_metas().len(),
                custom_command_count
            ))
        )?;
        self.out.flush()?;
        Ok(())
    }

    /// 输出一条普通提示信息（带 `[medal]` 前缀）。
    pub fn write_notice(&mut self, msg: &str) -> Result<(), CliError> {
        self.end_stream_section()?;
        writeln!(self.out, "{}", self.theme.cyan(&format!("[medal] {msg}")))?;
        self.out.flush()?;
        Ok(())
    }

    /// 输出多行纯文本报表（用于 `/help`、`/context`、`/diff`、`/tools`、`/doctor` 等）。
    pub fn write_plain(&mut self, text: &str) -> Result<(), CliError> {
        self.end_stream_section()?;
        writeln!(self.out, "{text}")?;
        self.out.flush()?;
        Ok(())
    }

    /// 以可视化进度条与分项列表渲染当前上下文预算占用情况（供 `/context` 使用）。
    pub fn render_context_breakdown(
        &mut self,
        breakdown: &ContextBreakdown,
    ) -> Result<(), CliError> {
        self.end_stream_section()?;
        let bar_width = 24usize;
        let filled = usize::from(breakdown.utilization_percent) * bar_width / 100;
        let empty = bar_width.saturating_sub(filled);
        let bar = format!("[{}{}]", "#".repeat(filled), "-".repeat(empty));

        writeln!(
            self.out,
            "{} {} {}% ({} / {} window, compact_at={}, {})",
            self.theme.bold("Context budget"),
            self.theme.cyan(&bar),
            breakdown.utilization_percent,
            breakdown.total_estimated_tokens,
            breakdown.context_window,
            breakdown.compaction_trigger_tokens,
            breakdown.estimate_source.label()
        )?;
        writeln!(
            self.out,
            "  system_prompt:     {:>8} tokens",
            breakdown.system_prompt_tokens
        )?;
        writeln!(
            self.out,
            "  tools_schema:      {:>8} tokens",
            breakdown.tools_tokens
        )?;
        writeln!(
            self.out,
            "  compaction_sum:    {:>8} tokens",
            breakdown.compaction_summary_tokens
        )?;
        writeln!(
            self.out,
            "  active_messages:   {:>8} tokens ({} msgs / {} branch entries / {} dag total)",
            breakdown.messages_tokens,
            breakdown.active_message_count,
            breakdown.active_entry_count,
            breakdown.total_dag_entries
        )?;
        if breakdown.needs_compaction {
            writeln!(
                self.out,
                "  {}",
                self.theme.yellow(
                    "note: context is at or above compaction trigger; /compact recommended"
                )
            )?;
        }
        self.out.flush()?;
        Ok(())
    }

    /// 渲染单条下行 [`AgentEvent`]。
    pub fn render_event(&mut self, event: &AgentEvent) -> Result<(), CliError> {
        match event {
            AgentEvent::ModelThinkingDelta { delta, .. } => self.render_thinking_delta(delta)?,
            AgentEvent::ModelTextDelta { delta, .. } => self.render_text_delta(delta)?,
            AgentEvent::ToolStarted { .. }
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::ToolFinished { .. }
            | AgentEvent::ApprovalRequested { .. }
            | AgentEvent::UserQuestionRequested { .. } => self.render_tool_event(event)?,
            AgentEvent::ContextCompacted { .. }
            | AgentEvent::ContextPruned { .. }
            | AgentEvent::TodoListUpdated { .. }
            | AgentEvent::PolicyModeChanged { .. }
            | AgentEvent::ThinkingChanged { .. }
            | AgentEvent::ModelChanged { .. }
            | AgentEvent::SessionRenamed { .. }
            | AgentEvent::SessionApprovalsCleared { .. }
            | AgentEvent::SessionForked { .. } => self.render_control_event(event)?,
            AgentEvent::Error { code, message, .. } => {
                self.end_stream_section()?;
                writeln!(
                    self.out,
                    "{} {message}",
                    self.theme.red(&format!("[error:{code:?}]"))
                )?;
                self.out.flush()?;
            }
            AgentEvent::TurnCompleted {
                usage, stop_reason, ..
            } => {
                self.end_stream_section()?;
                self.total_session_usage.accumulate(usage);
                let line = format_turn_summary(*stop_reason, *usage, self.pricing);
                writeln!(self.out, "{}", self.theme.dim(&line))?;
                self.out.flush()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn render_control_event(&mut self, event: &AgentEvent) -> Result<(), CliError> {
        self.end_stream_section()?;
        let line = match event {
            AgentEvent::ContextCompacted {
                checkpoint_id,
                estimated_tokens,
                ..
            } => format!("[compacted checkpoint {checkpoint_id}, ~{estimated_tokens} tokens]"),
            AgentEvent::ContextPruned {
                pruned_count,
                saved_bytes,
                ..
            } => format!(
                "[pruned {pruned_count} stale tool output(s), ~{} KB freed]",
                saved_bytes / 1024
            ),
            AgentEvent::TodoListUpdated { items } => {
                let done = items
                    .iter()
                    .filter(|t| t.status == medal_protocol::TodoStatus::Completed)
                    .count();
                let active = items
                    .iter()
                    .find(|t| t.status == medal_protocol::TodoStatus::InProgress)
                    .map(|t| format!(" · active: {}", t.content))
                    .unwrap_or_default();
                format!("[todos: {done}/{} done{active}]", items.len())
            }
            AgentEvent::PolicyModeChanged { previous, current } => format!(
                "[policy mode: {} -> {}]",
                format_policy_mode(*previous),
                format_policy_mode(*current)
            ),
            AgentEvent::ThinkingChanged { thinking } => {
                let desc = thinking
                    .effort
                    .map_or_else(|| "disabled".to_owned(), |e| e.as_str().to_owned());
                format!("[thinking effort: {desc}]")
            }
            AgentEvent::ModelChanged { previous, current } => {
                format!("[model: {previous} -> {current}]")
            }
            AgentEvent::SessionRenamed { title } => {
                format!("[session title: {title}]")
            }
            AgentEvent::SessionApprovalsCleared { cleared_count } => {
                format!("[cleared {cleared_count} session tool approval(s)]")
            }
            AgentEvent::SessionForked { new_head_id, .. } => {
                format!("[forked head -> {new_head_id}]")
            }
            _ => return Ok(()),
        };
        writeln!(self.out, "{}", self.theme.cyan(&line))?;
        self.out.flush()?;
        Ok(())
    }

    fn render_thinking_delta(&mut self, delta: &str) -> Result<(), CliError> {
        if self.section != RenderSection::Thinking {
            self.end_stream_section()?;
            write!(self.out, "{}", self.theme.dim("[thinking] "))?;
            self.section = RenderSection::Thinking;
        }
        write!(self.out, "{}", self.theme.dim(delta))?;
        self.out.flush()?;
        Ok(())
    }

    fn render_text_delta(&mut self, delta: &str) -> Result<(), CliError> {
        if self.section != RenderSection::Text {
            self.end_stream_section()?;
            self.section = RenderSection::Text;
        }
        write!(self.out, "{delta}")?;
        self.out.flush()?;
        Ok(())
    }

    fn render_tool_event(&mut self, event: &AgentEvent) -> Result<(), CliError> {
        match event {
            AgentEvent::ToolStarted { tool_name, .. } => {
                self.end_stream_section()?;
                writeln!(
                    self.out,
                    "{} {}",
                    self.theme.cyan("[tool]"),
                    self.theme.bold(tool_name),
                )?;
                self.out.flush()?;
            }
            AgentEvent::ToolProgress { message, .. } => {
                writeln!(self.out, "  {}", self.theme.dim(&format!("... {message}")))?;
                self.out.flush()?;
            }
            AgentEvent::ToolFinished {
                tool_name,
                is_error,
                output_preview,
                ..
            } => {
                self.end_stream_section()?;
                let badge = if *is_error {
                    self.theme.red("[err]")
                } else {
                    self.theme.green("[ok]")
                };
                let preview = if output_preview.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", output_preview.trim())
                };
                writeln!(self.out, "{badge} {tool_name}{}", self.theme.dim(&preview))?;
                self.out.flush()?;
            }
            AgentEvent::ApprovalRequested {
                tool_name,
                reason,
                input,
                ..
            } => {
                self.end_stream_section()?;
                let args = compact_json_preview(input, 140);
                writeln!(
                    self.out,
                    "{} {} — {}",
                    self.theme.yellow("[approval]"),
                    self.theme.bold(tool_name),
                    reason
                )?;
                writeln!(self.out, "  {}", self.theme.dim(&format!("args: {args}")))?;
                self.out.flush()?;
            }
            AgentEvent::UserQuestionRequested { request, .. } => {
                self.end_stream_section()?;
                writeln!(
                    self.out,
                    "{} {}",
                    self.theme.cyan("[question]"),
                    self.theme.bold(&request.question)
                )?;
                for (idx, opt) in request.options.iter().enumerate() {
                    let desc = opt
                        .description
                        .as_deref()
                        .map_or_else(String::new, |d| format!(" — {d}"));
                    writeln!(
                        self.out,
                        "  {}. {}{}",
                        idx + 1,
                        opt.label,
                        self.theme.dim(&desc)
                    )?;
                }
                self.out.flush()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn end_stream_section(&mut self) -> Result<(), CliError> {
        if self.section != RenderSection::Idle {
            writeln!(self.out)?;
            self.section = RenderSection::Idle;
        }
        Ok(())
    }
}

impl<W: Write> CommandSink for TerminalRenderer<W> {
    fn write_notice(&mut self, msg: &str) -> Result<(), CliError> {
        Self::write_notice(self, msg)
    }

    fn write_plain(&mut self, text: &str) -> Result<(), CliError> {
        Self::write_plain(self, text)
    }

    fn render_context_breakdown(&mut self, breakdown: &ContextBreakdown) -> Result<(), CliError> {
        Self::render_context_breakdown(self, breakdown)
    }

    fn render_event(&mut self, event: &AgentEvent) -> Result<(), CliError> {
        Self::render_event(self, event)
    }

    fn pricing(&self) -> Option<ModelPricing> {
        Self::pricing(self)
    }

    fn set_pricing(&mut self, pricing: Option<ModelPricing>) {
        Self::set_pricing(self, pricing);
    }
}

/// 格式化策略模式为人类可读小写标签。
pub fn format_policy_mode(mode: PolicyMode) -> &'static str {
    if mode == PolicyMode::Standard {
        "standard"
    } else if mode == PolicyMode::Plan {
        "plan"
    } else if mode == PolicyMode::AutoEdit {
        "auto-edit"
    } else if mode == PolicyMode::BypassApprovals {
        "bypass-approvals"
    } else if mode == PolicyMode::DangerouslyBypassAll {
        "dangerously-bypass-all"
    } else {
        "custom"
    }
}

fn format_turn_summary(
    stop_reason: StopReason,
    usage: TokenUsage,
    pricing: Option<ModelPricing>,
) -> String {
    let total_in = usage.total_input_tokens();
    let hit_pct = usage
        .cache_read_tokens
        .saturating_mul(100)
        .checked_div(total_in)
        .unwrap_or(0);
    let cost_part = pricing.map_or_else(String::new, |p| {
        format!(" | ~${:.4}", p.estimate_cost_usd(usage))
    });
    format!(
        "[done: {stop_reason:?} | in={total_in} (cache={hit_pct}%) out={}{cost_part}]",
        usage.output_tokens
    )
}

fn compact_json_preview(val: &Value, max_chars: usize) -> String {
    let raw = val.to_string();
    let mut chars = raw.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ToolCallId, TurnId};

    use super::*;

    #[test]
    fn renders_thinking_text_tools_and_turn_cost_cleanly() {
        let mut buf = Vec::new();
        let pricing = ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cache_read_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(2.5),
        };
        let mut renderer = TerminalRenderer::new(&mut buf, Theme::new(false), Some(pricing));
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("c1").unwrap();

        for evt in [
            AgentEvent::ModelThinkingDelta {
                turn_id,
                delta: "planning".to_owned(),
            },
            AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: "read_file".to_owned(),
                input: None,
            },
            AgentEvent::ToolFinished {
                turn_id,
                call_id,
                tool_name: "read_file".to_owned(),
                is_error: false,
                output_preview: "ok".to_owned(),
                output: None,
            },
            AgentEvent::ModelTextDelta {
                turn_id,
                delta: "All good.".to_owned(),
            },
            AgentEvent::TurnCompleted {
                turn_id,
                usage: TokenUsage {
                    input_tokens: 100_000,
                    output_tokens: 10_000,
                    cache_read_tokens: 900_000,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        ] {
            renderer.render_event(&evt).unwrap();
        }

        let output_text = String::from_utf8(buf).unwrap();
        assert!(output_text.contains("[thinking] planning"));
        assert!(output_text.contains("[tool] read_file"));
        assert!(output_text.contains("[ok] read_file: ok"));
        assert!(output_text.contains("All good."));
        assert!(output_text.contains("in=1000000 (cache=90%) out=10000"));
        assert!(output_text.contains("~$0.4800"));
    }
}
