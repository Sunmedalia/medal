//! `medal` 标准 Coding Agent 工具包（Layer 3）。
//!
//! # 架构定位
//! 本 crate 严格向内依赖 `medal-core` 与 `medal-protocol`，**不直接依赖 `medal-sandbox`**：
//! 文件与进程隔离全部通过 `ToolContext.sandbox`（`Arc<dyn ExecutionSandbox>`）注入，
//! 保持适配器之间彻底解耦并易于独立测试。
//!
//! 内置 9 个强类型工具（全部基于 `TypedTool` + `schemars` 自动生成 Schema）：
//! - 只读并发类（`ReadOnlyParallel`）：[`ReadFileTool`]（`read_file`）、[`ListDirTool`]（`list_dir`）、
//!   [`GlobTool`]（`glob`）、[`GrepTool`]（`grep`）；
//! - 变更串行屏障类（`MutatingSerial`）：[`WriteFileTool`]（`write_file`）、[`EditFileTool`]
//!   （`edit_file`）、[`MultiEditTool`]（`multi_edit`）、[`ShellExecTool`]（`shell_exec`）、
//!   [`SpawnSubagentTool`]（`spawn_subagent`）。

pub mod file_tracker;
pub mod fs_edit;
pub mod fs_list;
pub mod fs_multi_edit;
pub mod fs_read;
pub mod fs_write;
pub mod glob_tool;
pub mod grep_tool;
pub mod shell;
pub mod subagent_tool;
mod util;

use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{CoreError, SubagentSpawner, Tool, ToolProvider, ToolRegistry, TypedToolAdapter};

pub use file_tracker::FileReadTracker;
pub use fs_edit::{EditFileArgs, EditFileTool};
pub use fs_list::{ListDirArgs, ListDirTool};
pub use fs_multi_edit::{MultiEditArgs, MultiEditTool, SingleEdit};
pub use fs_read::{ReadFileArgs, ReadFileTool};
pub use fs_write::{WriteFileArgs, WriteFileTool};
pub use glob_tool::{GlobArgs, GlobTool};
pub use grep_tool::{GrepArgs, GrepOutputMode, GrepTool};
pub use shell::{ShellExecArgs, ShellExecTool, preferred_shell};
pub use subagent_tool::{SpawnSubagentArgs, SpawnSubagentTool};

/// 实现 [`ToolProvider`] 的标准 Coding 工具包组合器。
#[derive(Debug, Clone)]
pub struct CodingToolpack {
    spawner: Option<SubagentSpawner>,
    tracker: Arc<FileReadTracker>,
}

impl Default for CodingToolpack {
    fn default() -> Self {
        Self::new()
    }
}

impl CodingToolpack {
    /// 构造标准文件/目录/搜索/Shell 工具包（不含子代理委派），共享同一会话文件快照追踪器。
    pub fn new() -> Self {
        Self {
            spawner: None,
            tracker: Arc::new(FileReadTracker::new()),
        }
    }

    /// 注入自定义 [`FileReadTracker`]（如开启严格 read-before-edit 模式）。
    #[must_use]
    pub fn with_file_tracker(mut self, tracker: Arc<FileReadTracker>) -> Self {
        self.tracker = tracker;
        self
    }

    /// 注入 [`SubagentSpawner`] 以同时暴露 `spawn_subagent` 工具。
    #[must_use]
    pub fn with_subagent_spawner(mut self, spawner: SubagentSpawner) -> Self {
        self.spawner = Some(spawner);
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

        Ok(tools)
    }
}

/// 便捷注册入口：将全部标准 Coding 工具注册进指定 [`ToolRegistry`]。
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
