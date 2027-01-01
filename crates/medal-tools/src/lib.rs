//! `medal` 标准 Coding Agent 工具包（Layer 3）。
//!
//! # 架构定位
//! 本 crate 严格向内依赖 `medal-core` 与 `medal-protocol`，**不直接依赖 `medal-sandbox`**：
//! 文件与进程隔离全部通过 `ToolContext.sandbox`（`Arc<dyn ExecutionSandbox>`）注入，
//! 保持适配器之间彻底解耦并易于独立测试。
//!
//! 内置强类型工具（全部基于 `TypedTool` + `schemars` 自动生成 Schema）：
//! - 基础只读并发类（`ReadOnlyParallel`）：[`ReadFileTool`]（`read_file`）、[`ListDirTool`]（`list_dir`）、
//!   [`GlobTool`]（`glob`）、[`GrepTool`]（`grep`）、[`ShellBgPollTool`]（`shell_bg_poll`）、
//!   [`TodoReadTool`]（`todo_read`）；
//! - 变更/交互/串行屏障类（`MutatingSerial`）：[`WriteFileTool`]（`write_file`）、[`EditFileTool`]
//!   （`edit_file`）、[`MultiEditTool`]（`multi_edit`）、[`ShellExecTool`]（`shell_exec`）、
//!   [`ShellBgStartTool`]（`shell_bg_start`）、[`ShellBgStopTool`]（`shell_bg_stop`）、
//!   [`TodoWriteTool`]（`todo_write`）、[`AskUserTool`]（`ask_user`）；
//! - 动态并发子代理类：[`SpawnSubagentTool`]（`spawn_subagent`，默认 `read_only=true` 并行，`read_only=false` 串行）。

pub mod ask_user;
pub mod file_tracker;
pub mod fs_edit;
pub mod fs_list;
pub mod fs_multi_edit;
pub mod fs_read;
pub mod fs_write;
pub mod glob_tool;
pub mod grep_tool;
pub mod multimodal;
pub mod shell;
pub mod shell_bg;
pub mod skill;
pub mod subagent_tool;
pub mod todo;
mod util;

use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{CoreError, SubagentSpawner, Tool, ToolProvider, ToolRegistry, TypedToolAdapter};

pub use ask_user::{AskUserArgs, AskUserOptionArg, AskUserTool};
pub use file_tracker::{FileReadTracker, compute_sha256};
pub use fs_edit::{EditFileArgs, EditFileTool};
pub use fs_list::{ListDirArgs, ListDirTool};
pub use fs_multi_edit::{MultiEditArgs, MultiEditTool, SingleEdit};
pub use fs_read::{ReadFileArgs, ReadFileTool};
pub use fs_write::{WriteFileArgs, WriteFileTool};
pub use glob_tool::{GlobArgs, GlobTool};
pub use grep_tool::{GrepArgs, GrepOutputMode, GrepTool};
pub use shell::{ShellExecArgs, ShellExecTool, preferred_shell};
pub use shell_bg::{
    BackgroundJobSummary, BackgroundShellManager, ShellBgPollArgs, ShellBgPollTool,
    ShellBgStartArgs, ShellBgStartTool, ShellBgStopArgs, ShellBgStopTool,
};
pub use skill::{LoadSkillArgs, LoadSkillTool, SkillRecord, SkillStore};
pub use subagent_tool::{SpawnSubagentArgs, SpawnSubagentTool};
pub use todo::{
    TodoItemArg, TodoReadArgs, TodoReadTool, TodoStatusArg, TodoStore, TodoWriteArgs, TodoWriteTool,
};
pub use util::with_unified_diff;

/// 实现 [`ToolProvider`] 的标准 Coding 工具包组合器。
#[derive(Debug, Clone)]
pub struct CodingToolpack {
    spawner: Option<SubagentSpawner>,
    tracker: Arc<FileReadTracker>,
    todo_store: Arc<TodoStore>,
    include_todo_write: bool,
    include_ask_user: bool,
    bg_shells: Option<Arc<BackgroundShellManager>>,
    skill_store: Option<Arc<SkillStore>>,
}

impl Default for CodingToolpack {
    fn default() -> Self {
        Self::new()
    }
}

impl CodingToolpack {
    /// 构造基础 8 工具（文件/目录/搜索/Shell），共享同一会话文件快照追踪器（适用于子代理与轻量嵌入）。
    pub fn new() -> Self {
        Self {
            spawner: None,
            tracker: Arc::new(FileReadTracker::new()),
            todo_store: Arc::new(TodoStore::new()),
            include_todo_write: false,
            include_ask_user: false,
            bg_shells: None,
            skill_store: None,
        }
    }

    /// 注入自定义 [`FileReadTracker`]（如开启严格 read-before-edit 模式或跨热重载共享）。
    #[must_use]
    pub fn with_file_tracker(mut self, tracker: Arc<FileReadTracker>) -> Self {
        self.tracker = tracker;
        self
    }

    /// 注入会话共享 [`FileReadTracker`]（[`Self::with_file_tracker`] 的语义化别名，便于跨重建保留读快照）。
    #[must_use]
    pub fn with_shared_tracker(self, tracker: Arc<FileReadTracker>) -> Self {
        self.with_file_tracker(tracker)
    }

    /// 获取当前工具包持有的共享 [`FileReadTracker`] 句柄。
    pub fn file_tracker(&self) -> Arc<FileReadTracker> {
        Arc::clone(&self.tracker)
    }

    /// 注入会话共享 [`TodoStore`]，便于宿主在 `/resume`、`/rewind` 或热重载间保持 `todo_read`/`todo_write` 一致。
    #[must_use]
    pub fn with_todo_store(mut self, store: Arc<TodoStore>) -> Self {
        self.todo_store = store;
        self
    }

    /// 获取当前工具包持有的共享 [`TodoStore`] 句柄。
    pub fn todo_store(&self) -> Arc<TodoStore> {
        Arc::clone(&self.todo_store)
    }

    /// 注入 [`SubagentSpawner`] 以同时暴露 `spawn_subagent` 工具。
    #[must_use]
    pub fn with_subagent_spawner(mut self, spawner: SubagentSpawner) -> Self {
        self.spawner = Some(spawner);
        self
    }

    /// 控制是否暴露结构化任务进度工具 `todo_write` 与配套查询工具 `todo_read`。
    #[must_use]
    pub const fn with_todo_write(mut self, enabled: bool) -> Self {
        self.include_todo_write = enabled;
        self
    }

    /// 控制是否暴露交互式用户澄清工具 `ask_user`（建议仅在交互式 TUI/REPL 中启用）。
    #[must_use]
    pub const fn with_ask_user(mut self, enabled: bool) -> Self {
        self.include_ask_user = enabled;
        self
    }

    /// 注入会话级 [`BackgroundShellManager`] 以暴露 `shell_bg_start` / `shell_bg_poll` / `shell_bg_stop`。
    #[must_use]
    pub fn with_background_shell(mut self, manager: Arc<BackgroundShellManager>) -> Self {
        self.bg_shells = Some(manager);
        self
    }

    /// 注入会话共享 [`SkillStore`]；当存在模型可见 Skill 时暴露 `load_skill` 工具。
    #[must_use]
    pub fn with_skill_store(mut self, store: Arc<SkillStore>) -> Self {
        self.skill_store = Some(store);
        self
    }
}

#[async_trait]
impl ToolProvider for CodingToolpack {
    fn name(&self) -> &'static str {
        "coding-toolpack"
    }

    async fn list_tools(&self) -> Result<Vec<Arc<dyn Tool>>, CoreError> {
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(TypedToolAdapter::new(ReadFileTool::with_tracker(
                Arc::clone(&self.tracker),
            ))?),
            Arc::new(TypedToolAdapter::new(ListDirTool)?),
            Arc::new(TypedToolAdapter::new(WriteFileTool::with_tracker(
                Arc::clone(&self.tracker),
            ))?),
            Arc::new(TypedToolAdapter::new(EditFileTool::with_tracker(
                Arc::clone(&self.tracker),
            ))?),
            Arc::new(TypedToolAdapter::new(MultiEditTool::with_tracker(
                Arc::clone(&self.tracker),
            ))?),
            Arc::new(TypedToolAdapter::new(GlobTool)?),
            Arc::new(TypedToolAdapter::new(GrepTool)?),
            Arc::new(TypedToolAdapter::new(ShellExecTool)?),
        ];

        if let Some(spawner) = &self.spawner {
            tools.push(Arc::new(TypedToolAdapter::new(SpawnSubagentTool::new(
                spawner.clone(),
            ))?));
        }
        if self.include_todo_write {
            tools.push(Arc::new(TypedToolAdapter::new(TodoWriteTool::with_store(
                Arc::clone(&self.todo_store),
            ))?));
            tools.push(Arc::new(TypedToolAdapter::new(TodoReadTool::new(
                Arc::clone(&self.todo_store),
            ))?));
        }
        if self.include_ask_user {
            tools.push(Arc::new(TypedToolAdapter::new(AskUserTool)?));
        }
        if let Some(manager) = &self.bg_shells {
            tools.push(Arc::new(TypedToolAdapter::new(ShellBgStartTool::new(
                Arc::clone(manager),
            ))?));
            tools.push(Arc::new(TypedToolAdapter::new(ShellBgPollTool::new(
                Arc::clone(manager),
            ))?));
            tools.push(Arc::new(TypedToolAdapter::new(ShellBgStopTool::new(
                Arc::clone(manager),
            ))?));
        }
        if let Some(store) = &self.skill_store
            && store.has_model_skills()
        {
            tools.push(Arc::new(TypedToolAdapter::new(LoadSkillTool::new(
                Arc::clone(store),
            ))?));
        }

        Ok(tools)
    }
}

/// 便捷注册入口：将基础标准 Coding 工具（及可选 `spawn_subagent`）注册进指定 [`ToolRegistry`]。
pub async fn register_coding_tools(
    registry: &mut ToolRegistry,
    spawner: Option<SubagentSpawner>,
) -> Result<usize, CoreError> {
    let mut pack = CodingToolpack::new();
    if let Some(sp) = spawner {
        pack = pack.with_subagent_spawner(sp);
    }
    registry.register_provider(&pack).await
}
