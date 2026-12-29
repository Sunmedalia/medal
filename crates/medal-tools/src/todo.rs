//! `todo_write` 工具：维护会话活跃分支上的结构化任务清单（持久化至 DAG 并实时同步 UI）。

use std::collections::HashSet;
use std::fmt::Write as _;

use async_trait::async_trait;
use medal_core::{ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety, TodoItem, TodoStatus};
use schemars::JsonSchema;
use serde::Deserialize;

const MAX_TODO_ITEMS: usize = 50;

/// Status of a single task item in `todo_write`.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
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
#[derive(Debug, Clone, Copy, Default)]
pub struct TodoWriteTool;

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
