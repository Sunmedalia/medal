//! 进行中 Turn 阶段状态、活跃工具追踪与流式参数预览提取器。

use std::collections::VecDeque;

use medal_protocol::TurnId;
use serde_json::Value;

use crate::markdown::MarkdownStreamCollector;
use crate::wrap::truncate_str_to_width;

use super::MAX_STREAMING_TOOL_ARGS_BYTES;

/// 模型正在流式生成参数的工具调用状态（由 `AgentEvent::ModelToolCallDelta` 驱动）。
#[derive(Debug, Clone)]
pub struct StreamingToolCallState {
    /// 工具调用 ID。
    pub call_id: String,
    /// 工具名称。
    pub tool_name: String,
    /// 增量累积的原始 JSON 入参缓冲（受控上限 64KB）。
    pub args_buf: String,
    /// 已接收的累计参数字节数。
    pub args_bytes: usize,
    /// 首个增量到达时刻的逻辑时钟毫秒数。
    pub started_ms: u64,
    /// 从半成品 JSON 中增量提取的关键字段摘要（如 `path` / `command` / `pattern`）。
    pub preview_hint: Option<String>,
    scanner: PreviewScanner,
}

impl StreamingToolCallState {
    /// 构造新的流式工具调用参数收集状态。
    pub fn new(call_id: String, tool_name: String, started_ms: u64) -> Self {
        Self {
            call_id,
            tool_name,
            args_buf: String::new(),
            args_bytes: 0,
            started_ms,
            preview_hint: None,
            scanner: PreviewScanner::default(),
        }
    }

    /// 追加新的 JSON 入参片段并增量提取可读目标摘要。
    pub fn append_args(&mut self, delta: &str) {
        self.args_bytes = self.args_bytes.saturating_add(delta.len());
        let start = self.args_buf.len();
        if start < MAX_STREAMING_TOOL_ARGS_BYTES {
            let room = MAX_STREAMING_TOOL_ARGS_BYTES - self.args_buf.len();
            if delta.len() <= room {
                self.args_buf.push_str(delta);
            } else {
                let mut end = room;
                while end > 0 && !delta.is_char_boundary(end) {
                    end -= 1;
                }
                self.args_buf.push_str(&delta[..end]);
            }
        }
        self.update_preview(start);
    }

    // 某些提供商在参数片段后才发出工具名。此时按正确的字段优先级重放已有前缀一次。
    pub(super) fn set_tool_name(&mut self, name: String) {
        self.tool_name = name;
        self.scanner = PreviewScanner::default();
        self.preview_hint = None;
        self.update_preview(0);
    }

    fn update_preview(&mut self, start: usize) {
        if start < self.args_buf.len()
            && self.scanner.best_rank != Some(0)
            && let Some(hint) =
                self.scanner
                    .scan(&self.args_buf, start, preview_keys(&self.tool_name))
        {
            self.preview_hint = Some(hint);
        }
    }

    /// 格式化为人类可读的流式工具准备标题（如 `Edit(src/lib.rs)` 或 `Bash(cargo test…)`）。
    pub fn display_header(&self) -> String {
        let verb = match self.tool_name.as_str() {
            "read_file" => "Read",
            "list_dir" => "List",
            "edit_file" => "Edit",
            "multi_edit" => "MultiEdit",
            "write_file" => "Write",
            "glob" => "Glob",
            "grep" => "Grep",
            "shell_exec" => "Bash",
            "shell_bg_start" => "BgStart",
            "shell_bg_poll" => "BgPoll",
            "shell_bg_stop" => "BgStop",
            "todo_write" => "Todo",
            "ask_user" => "Ask",
            "spawn_subagent" => "Subagent",
            other if !other.is_empty() => other,
            _ => "tool",
        };
        match &self.preview_hint {
            Some(hint) => format!("{verb}({})", truncate_str_to_width(hint, 48)),
            None => verb.to_owned(),
        }
    }
}

/// 活跃 Turn 的细粒度实时阶段（用于状态条精准呈现当前瓶颈与进展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnPhase {
    /// 空闲态。
    Idle,
    /// 已发送请求，等待模型首个流式字节（TTFT）。
    Connecting,
    /// 正在接收模型推理/思考流。
    Thinking,
    /// 正在接收模型 Markdown 正文流。
    Streaming,
    /// 模型正在流式拼装工具调用 JSON 参数。
    PreparingTool,
    /// 正在执行一个或多个工具。
    RunningTools,
}

/// 运行中正在执行的单次工具状态。
#[derive(Debug, Clone)]
pub struct ActiveToolState {
    /// 工具调用 ID。
    pub call_id: String,
    /// 工具名。
    pub tool_name: String,
    /// 格式化后的一句话工具头。
    pub header: String,
    /// 精简入参 JSON。
    pub input: Option<Value>,
    /// 开始时刻的动画 Tick。
    pub started_tick: u64,
    /// 开始时刻的逻辑时钟毫秒数。
    pub started_ms: u64,
    /// 最新一条进度消息（向后兼容快速读取）。
    pub progress: Option<String>,
    /// 实时进度多行环形缓冲（最多保留 200 行）。
    pub progress_lines: VecDeque<String>,
    /// 本工具累计收到的进度行数。
    pub total_progress_lines: usize,
}

/// 单轮 Turn 进行中的流式收集状态。
#[derive(Debug, Default)]
pub struct TurnRuntimeState {
    /// 活跃 Turn ID（空闲时为 `None`）。
    pub turn_id: Option<TurnId>,
    /// 本轮启动时刻的动画 Tick。
    pub started_tick: u64,
    /// 本轮启动时刻的逻辑时钟毫秒数。
    pub started_ms: u64,
    /// 未提交的思考增量缓冲。
    pub thinking_buf: String,
    /// 思考开始时刻的 Tick。
    pub thinking_started_tick: Option<u64>,
    /// 思考开始时刻的逻辑时钟毫秒数。
    pub thinking_started_ms: Option<u64>,
    /// 增量 Markdown 收集器。
    pub markdown: MarkdownStreamCollector,
    /// 本轮累计收到的文本增量字节数。
    pub text_bytes: usize,
    /// 本轮累计收到的思考增量字节数。
    pub thinking_bytes: usize,
    /// 正在流式生成参数的工具调用列表。
    pub streaming_tool_calls: Vec<StreamingToolCallState>,
    /// 当前并发执行中的工具列表。
    pub active_tools: Vec<ActiveToolState>,
    /// 当前流式推理步重试退避状态提示（如 `↻ Retrying step (1/5) in 0.5s: ...`）。
    pub retry_status: Option<String>,
    /// 当前未提交推理步起始时的 `TranscriptLog` 条目数水位（用于重试/重置回滚幽灵思考条目）。
    pub step_transcript_watermark: usize,
    /// 当前未提交推理步起始时的累计正文增量字节水位。
    pub step_text_bytes_watermark: usize,
    /// 当前未提交推理步起始时的累计思考增量字节水位。
    pub step_thinking_bytes_watermark: usize,
    /// 当前未提交推理步是否已有部分渲染行被刷入 Inline 原生终端 Scrollback。
    pub step_scrollback_flushed: bool,
    /// 当前未提交推理步起始时 `pending_scrollback` 队列的长度水位。
    pub step_pending_scrollback_watermark: usize,
}

impl TurnRuntimeState {
    /// 推导当前活跃 Turn 所处的细粒度运行阶段。
    pub fn phase(&self, turn_pending: bool) -> TurnPhase {
        if self.turn_id.is_none() && !turn_pending {
            return TurnPhase::Idle;
        }
        if !self.active_tools.is_empty() {
            return TurnPhase::RunningTools;
        }
        if !self.streaming_tool_calls.is_empty() {
            return TurnPhase::PreparingTool;
        }
        if !self.markdown.full_markdown().is_empty() {
            return TurnPhase::Streaming;
        }
        if !self.thinking_buf.is_empty() {
            return TurnPhase::Thinking;
        }
        TurnPhase::Connecting
    }
}

fn preview_keys(tool_name: &str) -> &'static [&'static str] {
    match tool_name {
        "read_file" | "list_dir" | "edit_file" | "multi_edit" | "write_file" => &["path"],
        "shell_exec" | "shell_bg_start" => &["command"],
        "shell_bg_poll" | "shell_bg_stop" => &["job_id"],
        "glob" | "grep" => &["pattern", "path"],
        "ask_user" => &["question"],
        "spawn_subagent" => &["task", "prompt"],
        _ => &["path", "command", "pattern", "query", "url"],
    }
}

// 只识别预览所需的字符串字段，保留跨分片的引号和转义状态。
// 不解析工具输入或改变发给运行时的参数。
#[derive(Debug, Clone, Default)]
struct PreviewScanner {
    phase: PreviewPhase,
    // 保留已闭合字段的优先级，避免分片顺序影响 grep 等多字段工具的摘要。
    best_rank: Option<usize>,
    escaped: bool,
    value: String,
}

#[derive(Debug, Clone, Copy, Default)]
enum PreviewPhase {
    #[default]
    Outside,
    Quoted(usize),
    Colon(usize),
    OpeningQuote(usize),
    Value(usize),
}

impl PreviewScanner {
    fn scan(&mut self, raw: &str, start: usize, keys: &[&str]) -> Option<String> {
        use PreviewPhase::{Colon, OpeningQuote, Outside, Quoted, Value};
        let mut best = None;
        for (offset, ch) in raw[start..].char_indices() {
            let i = start + offset;
            match self.phase {
                Quoted(from) => {
                    if self.escaped {
                        self.escaped = false;
                    } else if ch == '\\' {
                        self.escaped = true;
                    } else if ch == '"' {
                        self.phase = keys
                            .iter()
                            .position(|&key| Some(key) == raw.get(from..i))
                            .map_or(Outside, Colon);
                    }
                }
                Colon(rank) if ch == ':' => self.phase = OpeningQuote(rank),
                OpeningQuote(rank) if ch == '"' => {
                    self.value.clear();
                    self.phase = Value(rank);
                }
                Colon(_) | OpeningQuote(_) if ch.is_whitespace() => {}
                Value(rank) => {
                    if !self.escaped && ch == '"' {
                        if rank < self.best_rank.unwrap_or(keys.len())
                            && !self.value.trim().is_empty()
                        {
                            best = Some(medal_protocol::collapse_whitespace_preview(
                                &self.value,
                                128,
                            ));
                            self.best_rank = Some(rank);
                            if rank == 0 {
                                break;
                            }
                        }
                        self.phase = Outside;
                    } else if !self.escaped && ch == '\\' {
                        self.escaped = true;
                    } else {
                        let escaped = std::mem::take(&mut self.escaped);
                        if self.value.len() < 96 {
                            match (escaped, ch) {
                                (true, 'n' | 't') => self.value.push(' '),
                                (true, 'r') => {}
                                _ => self.value.push(ch),
                            }
                        }
                    }
                }
                _ => self.phase = if ch == '"' { Quoted(i + 1) } else { Outside },
            }
        }
        if let Value(rank) = self.phase
            && rank < self.best_rank.unwrap_or(keys.len())
            && self.value.len() >= 16
            && !self.value.trim().is_empty()
        {
            return Some(medal_protocol::collapse_whitespace_preview(
                &self.value,
                128,
            ));
        }
        best
    }
}
