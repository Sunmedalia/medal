//! `todo_write` / `todo_read` 工具：维护并读取会话活跃分支上的结构化任务清单（持久化至 DAG 并实时同步 UI）。

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use medal_core::{ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety, TodoItem, TodoStatus};
use schemars::JsonSchema;
use serde::Deserialize;

const MAX_TODO_ITEMS: usize = 50;

/// 线程安全的会话级任务清单共享存储，供 [`TodoWriteTool`] 与 [`TodoReadTool`] 共享读写，
/// 并支持由宿主运行时在 `/resume`、`/rewind` 或切换分支时同步最新快照。
#[derive(Debug, Default)]
pub struct TodoStore {
    items: RwLock<Vec<TodoItem>>,
}

impl TodoStore {
    /// 构造空的任务清单存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 获取当前任务清单的完整拷贝。
    pub fn get(&self) -> Vec<TodoItem> {
        self.items
            .read()
            .map_or_else(|_| Vec::new(), |guard| guard.clone())
    }

    /// 原子替换当前任务清单快照。
    pub fn set(&self, items: Vec<TodoItem>) {
        if let Ok(mut guard) = self.items.write() {
            *guard = items;
        }
    }

    /// 清空当前任务清单快照。
    pub fn clear(&self) {
        if let Ok(mut guard) = self.items.write() {
            guard.clear();
        }
    }
}

/// Status of a single task item in `todo_write` / `todo_read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatusArg {
    /// Not started yet.
    Pending,
    /// Currently being worked on.
    InProgress,
    /// Finished successfully.
    Completed,
    /// No longer needed or skipped.
    Cancelled,
}

impl From<TodoStatusArg> for TodoStatus {
    fn from(value: TodoStatusArg) -> Self {
        match value {
            TodoStatusArg::Pending => Self::Pending,
            TodoStatusArg::InProgress => Self::InProgress,
            TodoStatusArg::Completed => Self::Completed,
            TodoStatusArg::Cancelled => Self::Cancelled,
        }
    }
}

/// Single task entry accepted by `todo_write`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TodoItemArg {
    /// Stable unique task identifier (e.g. "1", "setup-tests").
    pub id: String,
    /// Concise, actionable description of the task.
    pub content: String,
    /// Current status of the task.
    pub status: TodoStatusArg,
}

/// Strongly-typed arguments for `todo_write`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TodoWriteArgs {
    /// Complete updated ordered task list (replaces the previous checklist atomically).
    pub items: Vec<TodoItemArg>,
}

/// 会话级结构化任务进度更新工具（`todo_write`）。
#[derive(Debug, Clone, Default)]
pub struct TodoWriteTool {
    store: Option<Arc<TodoStore>>,
}

impl TodoWriteTool {
    /// 构造不带共享存储的独立 `todo_write` 工具。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入共享 [`TodoStore`]，使写入后的任务清单立即对 [`TodoReadTool`] 可见。
    #[must_use]
    pub fn with_store(store: Arc<TodoStore>) -> Self {
        Self { store: Some(store) }
    }
}

#[async_trait]
impl TypedTool for TodoWriteTool {
    type Args = TodoWriteArgs;

    fn name(&self) -> &'static str {
        "todo_write"
    }

    fn description(&self) -> &'static str {
        "Create or atomically replace the session's structured task checklist to track multi-step work progress. Keep at most one task in_progress at a time and mark tasks completed promptly."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::Pure
    }

    async fn execute_typed(
        &self,
        _ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        if args.items.len() > MAX_TODO_ITEMS {
            return Err(ToolError::InvalidInput {
                message: format!(
                    "todo list cannot exceed {MAX_TODO_ITEMS} items (got {})",
                    args.items.len()
                ),
            });
        }

        let mut seen_ids = HashSet::with_capacity(args.items.len());
        let mut items = Vec::with_capacity(args.items.len());
        let mut completed = 0usize;
        let mut in_progress = 0usize;
        let mut pending = 0usize;
        let mut cancelled = 0usize;

        for raw in args.items {
            let id = raw.id.trim().to_owned();
            if id.is_empty() {
                return Err(ToolError::InvalidInput {
                    message: "todo item id must not be empty".to_owned(),
                });
            }
            if !seen_ids.insert(id.clone()) {
                return Err(ToolError::InvalidInput {
                    message: format!("duplicate todo item id '{id}'"),
                });
            }
            let content = raw.content.trim().to_owned();
            if content.is_empty() {
                return Err(ToolError::InvalidInput {
                    message: format!("todo item '{id}' content must not be empty"),
                });
            }
            let status: TodoStatus = raw.status.into();
            match status {
                TodoStatus::Completed => completed += 1,
                TodoStatus::InProgress => in_progress += 1,
                TodoStatus::Pending => pending += 1,
                TodoStatus::Cancelled => cancelled += 1,
            }
            items.push(TodoItem {
                id,
                content,
                status,
            });
        }

        if let Some(store) = &self.store {
            store.set(items.clone());
        }

        let mut summary = format!(
            "Todo list updated ({} total: {completed} completed, {in_progress} in_progress, {pending} pending, {cancelled} cancelled).",
            items.len()
        );
        if in_progress > 1 {
            let _ = write!(
                summary,
                " Note: {in_progress} tasks are marked in_progress; prefer keeping a single active task."
            );
        }

        Ok(ToolOutput::text(summary).with_todo_update(items))
    }
}

/// Strongly-typed arguments for `todo_read`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TodoReadArgs {
    /// Optional status filter to return only tasks with a specific status.
    #[serde(default)]
    pub status: Option<TodoStatusArg>,
}

/// 会话级结构化任务清单只读查询工具（`todo_read`）。
#[derive(Debug, Clone)]
pub struct TodoReadTool {
    store: Arc<TodoStore>,
}

impl TodoReadTool {
    /// 注入会话共享 [`TodoStore`] 构造只读任务清单查询工具。
    pub const fn new(store: Arc<TodoStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TypedTool for TodoReadTool {
    type Args = TodoReadArgs;

    fn name(&self) -> &'static str {
        "todo_read"
    }

    fn description(&self) -> &'static str {
        "Read the current session's structured task checklist maintained by todo_write (useful after context compaction or to review remaining steps)."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::ReadOnlyParallel
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::Pure
    }

    async fn execute_typed(
        &self,
        _ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        let items = self.store.get();
        if items.is_empty() {
            return Ok(ToolOutput::text("No todos in the current session."));
        }

        let mut completed = 0usize;
        let mut in_progress = 0usize;
        let mut pending = 0usize;
        let mut cancelled = 0usize;
        for item in &items {
            match item.status {
                TodoStatus::Completed => completed += 1,
                TodoStatus::InProgress => in_progress += 1,
                TodoStatus::Pending => pending += 1,
                TodoStatus::Cancelled => cancelled += 1,
            }
        }

        let filter: Option<TodoStatus> = args.status.map(Into::into);
        let filtered: Vec<&TodoItem> = items
            .iter()
            .filter(|item| filter.is_none_or(|wanted| item.status == wanted))
            .collect();

        let mut out = format!(
            "Todo list ({} total: {completed} completed, {in_progress} in_progress, {pending} pending, {cancelled} cancelled):",
            items.len()
        );
        if filtered.is_empty() {
            out.push_str("\n(no items match the requested status filter)");
            return Ok(ToolOutput::text(out));
        }

        for item in filtered {
            let status_label = match item.status {
                TodoStatus::Pending => "pending",
                TodoStatus::InProgress => "in_progress",
                TodoStatus::Completed => "completed",
                TodoStatus::Cancelled => "cancelled",
            };
            let _ = write!(out, "\n- [{status_label}] ({}) {}", item.id, item.content);
        }

        Ok(ToolOutput::text(out))
    }
}
