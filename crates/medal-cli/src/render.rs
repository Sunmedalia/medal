//! 终端流式输出渲染器：分节展示 Thinking、正文、工具执行进度、审批提示、上下文占比与费用账单。

use std::io::Write;

use medal_core::{ContextBreakdown, ThinkingMode};
use medal_protocol::{AgentEvent, StopReason, TokenUsage};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SanitizerState {
    Normal,
    AfterEsc,
    InCsi,
    InOsc,
    InOscEsc,
    InStringSeq,
    InStringEsc,
}

const MAX_ESC_SEQ_LEN: usize = 4096;

/// 流式终端转义序列与危险控制字符消毒状态机（支持跨分片拦截 CSI/OSC/DCS/APC/BiDi 注入）。
#[derive(Debug, Clone)]
struct EscapeSanitizer {
    state: SanitizerState,
    seq_len: usize,
}

impl EscapeSanitizer {
    const fn new() -> Self {
        Self {
            state: SanitizerState::Normal,
            seq_len: 0,
        }
    }

    const fn reset(&mut self) {
        self.state = SanitizerState::Normal;
        self.seq_len = 0;
    }

    fn push_str(&mut self, input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        for ch in input.chars() {
            self.push_char(ch, &mut out);
        }
        out
    }

    fn push_char(&mut self, ch: char, out: &mut String) {
        match self.state {
            SanitizerState::Normal => match ch {
                '\x1b' => self.state = SanitizerState::AfterEsc,
                // 8-bit C1 序列入口
                '\u{009B}' => {
                    self.state = SanitizerState::InCsi;
                    self.seq_len = 0;
                }
                '\u{009D}' => {
                    self.state = SanitizerState::InOsc;
                    self.seq_len = 0;
                }
                '\u{0090}' | '\u{0098}' | '\u{009E}' | '\u{009F}' => {
                    self.state = SanitizerState::InStringSeq;
                    self.seq_len = 0;
                }
                '\n' | '\t' => out.push(ch),
                c if is_dangerous_control_or_bidi(c) => {}
                c => out.push(c),
            },
            SanitizerState::AfterEsc => match ch {
                '[' => {
                    self.state = SanitizerState::InCsi;
                    self.seq_len = 0;
                }
                ']' => {
                    self.state = SanitizerState::InOsc;
                    self.seq_len = 0;
                }
                'P' | 'X' | '^' | '_' => {
                    self.state = SanitizerState::InStringSeq;
                    self.seq_len = 0;
                }
                // 2-byte / 3-byte ESC 序列中间字节（0x20..=0x2F），等待终结符
                '\x20'..='\x2F' => {}
                // 标准 ESC 终结字节（0x30..=0x7E）消耗后回到正文
                '\x30'..='\x7E' => self.reset(),
                // 遇到新 ESC 则重新识别，其余直接回到正文并重新处理当前字符
                '\x1b' => self.state = SanitizerState::AfterEsc,
                other => {
                    self.reset();
                    self.push_char(other, out);
                }
            },
            SanitizerState::InCsi => {
                // CSI 参数字节 0x30..=0x3F、中间字节 0x20..=0x2F；终结字节 0x40..=0x7E 结束序列
                if ('\x40'..='\x7E').contains(&ch) {
                    self.reset();
                } else if ch == '\x1b' {
                    self.state = SanitizerState::AfterEsc;
                    self.seq_len = 0;
                } else if !('\x20'..='\x3F').contains(&ch) {
                    self.reset();
                    self.push_char(ch, out);
                } else {
                    self.seq_len = self.seq_len.saturating_add(1);
                    if self.seq_len > MAX_ESC_SEQ_LEN {
                        self.reset();
                    }
                }
            }
            SanitizerState::InOsc | SanitizerState::InStringSeq => match ch {
                '\x07' | '\u{009C}' => self.reset(),
                '\x1b' => {
                    self.state = if self.state == SanitizerState::InOsc {
                        SanitizerState::InOscEsc
                    } else {
                        SanitizerState::InStringEsc
                    };
                }
                '\n' => {
                    self.reset();
                    out.push('\n');
                }
                _ => {
                    self.seq_len = self.seq_len.saturating_add(1);
                    if self.seq_len > MAX_ESC_SEQ_LEN {
                        self.reset();
                    }
                }
            },
            SanitizerState::InOscEsc | SanitizerState::InStringEsc => match ch {
                '\\' => self.reset(),
                '\x1b' => {
                    self.state = SanitizerState::AfterEsc;
                    self.seq_len = 0;
                }
                '\n' => {
                    self.reset();
                    out.push('\n');
                }
                other => {
                    self.state = SanitizerState::AfterEsc;
                    self.seq_len = 0;
                    self.push_char(other, out);
                }
            },
        }
    }
}

const fn is_dangerous_control_or_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\x00'..='\x08'
            | '\x0B'..='\x1F'
            | '\x7F'
            | '\u{0080}'..='\u{009F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
    )
}

/// 清除不可信文本中的 ANSI/CSI/OSC/DCS/APC/PM/SOS 终端转义序列、危险 C0/C1 控制字符
/// 与 Unicode `BiDi` 方向覆盖字符（Trojan Source），同时无损保留合法 UTF-8、CJK、`\n` 与 `\t`。
pub fn sanitize_terminal_text(text: &str) -> String {
    let mut sanitizer = EscapeSanitizer::new();
    sanitizer.push_str(text)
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
    stream_sanitizer: EscapeSanitizer,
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
            stream_sanitizer: EscapeSanitizer::new(),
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
            | AgentEvent::ApprovalReviewed { .. }
            | AgentEvent::SessionApprovalsCleared { .. }
            | AgentEvent::SessionForked { .. } => self.render_control_event(event)?,
            AgentEvent::StepRetry {
                attempt,
                max_attempts,
                reason,
                delay_ms,
                ..
            } => {
                self.end_stream_section()?;
                let safe_reason = sanitize_terminal_text(reason);
                let delay_label = if *delay_ms < 1000 {
                    format!("{delay_ms}ms")
                } else {
                    let secs = delay_ms / 1000;
                    let tenths = (delay_ms % 1000) / 100;
                    format!("{secs}.{tenths}s")
                };
                writeln!(
                    self.out,
                    "{} attempt {attempt}/{max_attempts} in {delay_label}: {safe_reason}",
                    self.theme.yellow("[retry]")
                )?;
                self.out.flush()?;
            }
            AgentEvent::ModelStepReset { reason, .. } => {
                self.end_stream_section()?;
                let safe_reason = sanitize_terminal_text(reason);
                writeln!(
                    self.out,
                    "{} {safe_reason}",
                    self.theme.yellow("[step reset]")
                )?;
                self.out.flush()?;
            }
            AgentEvent::ModelToolCallDropped { call_id, .. } => {
                self.end_stream_section()?;
                let safe_id = sanitize_terminal_text(&call_id.to_string());
                writeln!(
                    self.out,
                    "{} dropped incomplete tool call {safe_id}",
                    self.theme.dim("[tool]")
                )?;
                self.out.flush()?;
            }
            AgentEvent::Error { code, message, .. } => {
                self.end_stream_section()?;
                let safe_msg = sanitize_terminal_text(message);
                writeln!(
                    self.out,
                    "{} {safe_msg}",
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
                    .map(|t| format!(" · active: {}", sanitize_terminal_text(&t.content)))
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
                format!(
                    "[model: {} -> {}]",
                    sanitize_terminal_text(previous),
                    sanitize_terminal_text(current)
                )
            }
            AgentEvent::SessionRenamed { title } => {
                format!("[session title: {}]", sanitize_terminal_text(title))
            }
            AgentEvent::ApprovalReviewed {
                tool_name, review, ..
            } => format!(
                "[{}]",
                sanitize_terminal_text(&format!("{tool_name} · {review}"))
            ),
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
        let safe = self.stream_sanitizer.push_str(delta);
        if !safe.is_empty() {
            write!(self.out, "{}", self.theme.dim(&safe))?;
            self.out.flush()?;
        }
        Ok(())
    }

    fn render_text_delta(&mut self, delta: &str) -> Result<(), CliError> {
        if self.section != RenderSection::Text {
            self.end_stream_section()?;
            self.section = RenderSection::Text;
        }
        let safe = self.stream_sanitizer.push_str(delta);
        if !safe.is_empty() {
            write!(self.out, "{safe}")?;
            self.out.flush()?;
        }
        Ok(())
    }

    fn render_tool_event(&mut self, event: &AgentEvent) -> Result<(), CliError> {
        match event {
            AgentEvent::ToolStarted { tool_name, .. } => {
                self.end_stream_section()?;
                let safe_name = sanitize_terminal_text(tool_name);
                writeln!(
                    self.out,
                    "{} {}",
                    self.theme.cyan("[tool]"),
                    self.theme.bold(&safe_name),
                )?;
                self.out.flush()?;
            }
            AgentEvent::ToolProgress { message, .. } => {
                let safe_msg = sanitize_terminal_text(message);
                writeln!(self.out, "  {}", self.theme.dim(&format!("... {safe_msg}")))?;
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
                let safe_name = sanitize_terminal_text(tool_name);
                let safe_preview = sanitize_terminal_text(output_preview);
                let preview = if safe_preview.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", safe_preview.trim())
                };
                writeln!(self.out, "{badge} {safe_name}{}", self.theme.dim(&preview))?;
                self.out.flush()?;
            }
            AgentEvent::ApprovalRequested {
                tool_name,
                reason,
                input,
                ..
            } => {
                self.end_stream_section()?;
                let safe_name = sanitize_terminal_text(tool_name);
                let safe_reason = sanitize_terminal_text(reason);
                let args = sanitize_terminal_text(&compact_json_preview(input, 140));
                let bypass = input
                    .get("bypass_sandbox")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let badge = if bypass {
                    self.theme.red("[approval · OUTSIDE SANDBOX]")
                } else if reason.starts_with("[SANDBOX RETRY]") {
                    self.theme.yellow("[approval · SANDBOX RETRY]")
                } else if medal_core::has_sandbox_overrides(input) {
                    self.theme.yellow("[approval · SANDBOX OVERRIDE]")
                } else {
                    self.theme.yellow("[approval]")
                };
                writeln!(
                    self.out,
                    "{badge} {} — {}",
                    self.theme.bold(&safe_name),
                    safe_reason
                )?;
                writeln!(self.out, "  {}", self.theme.dim(&format!("args: {args}")))?;
                self.out.flush()?;
            }
            AgentEvent::UserQuestionRequested { request, .. } => {
                self.end_stream_section()?;
                let safe_q = sanitize_terminal_text(&request.question);
                writeln!(
                    self.out,
                    "{} {}",
                    self.theme.cyan("[question]"),
                    self.theme.bold(&safe_q)
                )?;
                for (idx, opt) in request.options.iter().enumerate() {
                    let safe_label = sanitize_terminal_text(&opt.label);
                    let desc = opt
                        .description
                        .as_deref()
                        .map_or_else(String::new, |d| format!(" — {}", sanitize_terminal_text(d)));
                    writeln!(
                        self.out,
                        "  {}. {}{}",
                        idx + 1,
                        safe_label,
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
        self.stream_sanitizer.reset();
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

pub use medal_app::settings::format_policy_mode;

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
                spill_path: None,
                original_output_bytes: None,
            },
            AgentEvent::StepRetry {
                turn_id,
                attempt: 1,
                max_attempts: 5,
                reason: "transient\x1b[31m error".to_owned(),
                delay_ms: 1500,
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
        assert!(output_text.contains("[retry] attempt 1/5 in 1.5s: transient error"));
        assert!(!output_text.contains('\x1b'));
        assert!(output_text.contains("All good."));
        assert!(output_text.contains("in=1000000 (cache=90%) out=10000"));
        assert!(output_text.contains("~$0.4800"));
    }

    #[test]
    fn sanitizes_osc_csi_dcs_c0_and_bidi_while_preserving_utf8_and_whitespace() {
        // OSC title injection (BEL & ST terminated), CSI cursor hijack, DCS/APC, C0, BiDi
        let hostile = concat!(
            "hello \x1b]0;PWNED TITLE\x07world\x1b]52;c;YWFh\x1b\\",
            "\x1b[2J\x1b[H\x1b[31mred\x1b[0m",
            "\x1bP1$q\x1b\\\x1b_apc\x1b\\",
            "\x00\x07\x08\r\n\t中文测试 🚀 ",
            "\u{202E}evil\u{202C}\u{2066}iso\u{2069}\u{200E}\u{200F}\u{061C}"
        );
        let cleaned = sanitize_terminal_text(hostile);
        assert_eq!(cleaned, "hello worldred\n\t中文测试 🚀 eviliso");
        assert!(!cleaned.contains('\x1b'));
        assert!(!cleaned.contains('\x07'));
        assert!(!cleaned.contains('\u{202E}'));
        assert!(!cleaned.contains('\u{2066}'));
        assert!(!cleaned.contains('\u{200F}'));
        assert!(!cleaned.contains('\u{061C}'));
    }

    #[test]
    fn terminal_renderer_sanitizes_split_streaming_escapes_and_tool_previews() {
        let mut buf = Vec::new();
        let mut renderer = TerminalRenderer::new(&mut buf, Theme::new(false), None);
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("c-sec").unwrap();

        for evt in [
            AgentEvent::ModelThinkingDelta {
                turn_id,
                delta: "think\x1b[31m_safe\u{202E}".to_owned(),
            },
            // Split OSC title injection across two text deltas
            AgentEvent::ModelTextDelta {
                turn_id,
                delta: "prefix \x1b]0;evil".to_owned(),
            },
            AgentEvent::ModelTextDelta {
                turn_id,
                delta: "_title\x07suffix\n\t中文".to_owned(),
            },
            AgentEvent::ToolFinished {
                turn_id,
                call_id,
                tool_name: "shell_exec".to_owned(),
                is_error: false,
                output_preview: "\x1b[2Jclean\u{2066}out\u{2069}".to_owned(),
                output: None,
                spill_path: None,
                original_output_bytes: None,
            },
        ] {
            renderer.render_event(&evt).unwrap();
        }

        let output_text = String::from_utf8(buf).unwrap();
        assert!(output_text.contains("[thinking] think_safe"));
        assert!(output_text.contains("prefix suffix\n\t中文"));
        assert!(output_text.contains("[ok] shell_exec: cleanout"));
        assert!(!output_text.contains('\x1b'));
        assert!(!output_text.contains("evil_title"));
        assert!(!output_text.contains('\u{202E}'));
        assert!(!output_text.contains('\u{2066}'));
    }

    #[test]
    fn unterminated_osc_dcs_apc_sequences_recover_on_newline_or_max_len() {
        assert_eq!(sanitize_terminal_text("\x1b]0;evil\nhello"), "\nhello");
        assert_eq!(sanitize_terminal_text("\x1bPevil\nhello"), "\nhello");
        assert_eq!(sanitize_terminal_text("\x1b_evil\nhello"), "\nhello");

        let huge_unterminated = format!("\x1b]0;{}RECOVERED", "a".repeat(MAX_ESC_SEQ_LEN + 1));
        let cleaned = sanitize_terminal_text(&huge_unterminated);
        assert!(cleaned.ends_with("RECOVERED"), "cleaned={cleaned:?}");
        assert!(!cleaned.contains('\x1b'));
    }

    #[test]
    fn renders_model_step_reset_and_tool_call_dropped_cleanly() {
        let mut buf = Vec::new();
        let mut renderer = TerminalRenderer::new(&mut buf, Theme::new(false), None);
        let turn_id = TurnId::new();
        let call_id = ToolCallId::new("call_drop_1").unwrap();

        for evt in [
            AgentEvent::ModelTextDelta {
                turn_id,
                delta: "partial".to_owned(),
            },
            AgentEvent::ModelStepReset {
                turn_id,
                reason: "timeout\x1b[31m reset".to_owned(),
            },
            AgentEvent::ModelToolCallDropped { turn_id, call_id },
        ] {
            renderer.render_event(&evt).unwrap();
        }

        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("[step reset] timeout reset"), "{out}");
        assert!(
            out.contains("[tool] dropped incomplete tool call call_drop_1"),
            "{out}"
        );
        assert!(!out.contains('\x1b'));
    }
}
