//! `spawn_subagent` 工具：通过 [`SubagentSpawner`] 将子任务委派给受限隔离子代理。

use std::collections::BTreeSet;
use std::fmt;

use async_trait::async_trait;
use medal_core::{
    CoreError, SubagentSpawner, SubagentSpec, ToolContext, ToolError, ToolOutput, TypedTool,
};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

const DEFAULT_SUBAGENT_STEPS: usize = 10;
const MAX_SUBAGENT_STEPS: usize = 24;

/// `spawn_subagent` 工具的强类型入参。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SpawnSubagentArgs {
    /// 分配给子代理的明确任务描述。
    pub prompt: String,
    /// 可选子代理系统提示词（默认专注只读调研与精准汇总）。
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// 可选工具白名单（未指定时继承全部非高危只读工具并受收紧策略约束）。
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// 子代理最大推理步数上限（默认 10，最大 24）。
    #[serde(default)]
    pub max_steps: Option<usize>,
}

/// 派生受限隔离子代理的工具封装（`spawn_subagent`）。
#[derive(Clone)]
pub struct SpawnSubagentTool {
    spawner: SubagentSpawner,
}

impl fmt::Debug for SpawnSubagentTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpawnSubagentTool")
            .field("spawner", &self.spawner)
            .finish()
    }
}

impl SpawnSubagentTool {
    /// 包装给定的 [`SubagentSpawner`] 构造委派工具。
    pub const fn new(spawner: SubagentSpawner) -> Self {
        Self { spawner }
    }
}

#[async_trait]
impl TypedTool for SpawnSubagentTool {
    type Args = SpawnSubagentArgs;

    fn name(&self) -> &'static str {
        "spawn_subagent"
    }

    fn description(&self) -> &'static str {
        "Delegate a focused sub-task to an isolated child agent with tightened non-interactive permissions."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::Subagent
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        if args.prompt.trim().is_empty() {
            return Err(ToolError::InvalidInput {
                message: "prompt must not be empty".to_owned(),
            });
        }

        let allowed_tools = args
            .allowed_tools
            .map(|list| list.into_iter().collect::<BTreeSet<String>>());
        let max_steps = args
            .max_steps
            .unwrap_or(DEFAULT_SUBAGENT_STEPS)
            .clamp(1, MAX_SUBAGENT_STEPS);

        let system_prompt = args.system_prompt.unwrap_or_else(|| {
            "You are a focused subagent executing a scoped task. Be concise, accurate, and cite exact file paths and facts.".to_owned()
        });

        let result = self
            .spawner
            .run(
                SubagentSpec {
                    prompt: args.prompt,
                    system_prompt,
                    model_override: None,
                    allowed_tools,
                    max_steps,
                },
                ctx.cancel,
                &ctx.progress,
            )
            .await
            .map_err(|err| match err {
                CoreError::Cancelled => ToolError::Cancelled,
                other => ToolError::ExecutionFailed {
                    message: format!("subagent failed: {other}"),
                },
            })?;

        Ok(ToolOutput::text(format!(
            "[subagent session={} stop={:?} tokens={}]\n{}",
            result.session_id,
            result.stop_reason,
            result.usage.total_tokens(),
            result.final_text
        )))
    }
}
