//! `spawn_subagent` 工具：通过 [`SubagentSpawner`] 将子任务委派给受限隔离子代理。

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    CoreError, ReasoningEffort, SubagentSpawner, SubagentSpec, ThinkingConfig, ToolContext,
    ToolError, ToolOutput, TypedTool, subagent::DEFAULT_SUBAGENT_MAX_CONCURRENCY,
};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

const DEFAULT_SUBAGENT_STEPS: usize = 10;
const MAX_SUBAGENT_STEPS: usize = 24;
const SUBAGENT_MAX_TIMEOUT_SECS: u64 = 600;

/// Strongly-typed arguments for `spawn_subagent`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SpawnSubagentArgs {
    /// Focused task description assigned to the child agent.
    pub prompt: String,
    /// Optional system prompt for the child agent (defaults to concise research & fact synthesis).
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Optional model override (e.g. a faster/cheaper model for read-only codebase research).
    #[serde(default)]
    pub model: Option<String>,
    /// Optional reasoning effort override: "off", "low", "medium", "high", "xhigh", or "max".
    #[serde(default)]
    pub effort: Option<String>,
    /// Restrict child agent strictly to read-only tools so sibling subagents run safely in parallel (default: true).
    #[serde(default)]
    pub read_only: Option<bool>,
    /// Optional tool allowlist (still bounded by tightened subagent policy).
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// Maximum reasoning steps for the child agent (default: 10, max: 24).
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
    /// 包装给定的 [`SubagentSpawner`] 构造委派工具（未配置限流时自动启用默认并发上限 4）。
    pub fn new(mut spawner: SubagentSpawner) -> Self {
        if spawner.concurrency_limit.is_none() {
            spawner = spawner.with_concurrency_limit(DEFAULT_SUBAGENT_MAX_CONCURRENCY);
        }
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
        "Delegate a focused sub-task to an isolated child agent. Defaults to read_only=true so multiple research subagents run in parallel safely; supports optional model/effort overrides for faster exploration."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::ReadOnlyParallel
    }

    fn concurrency_for(&self, input: &Value) -> ConcurrencySafety {
        if input.get("read_only").and_then(Value::as_bool) == Some(false) {
            ConcurrencySafety::MutatingSerial
        } else {
            ConcurrencySafety::ReadOnlyParallel
        }
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::Subagent
    }

    fn max_timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(SUBAGENT_MAX_TIMEOUT_SECS))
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

        let thinking_override = match args.effort.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(raw) => Some(parse_effort_override(raw)?),
        };
        let model_override = args
            .model
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty());
        let read_only = args.read_only.unwrap_or(true);

        let allowed_tools = args
            .allowed_tools
            .map(|list| list.into_iter().collect::<BTreeSet<String>>());
        let max_steps = args
            .max_steps
            .unwrap_or(DEFAULT_SUBAGENT_STEPS)
            .clamp(1, MAX_SUBAGENT_STEPS);

        let system_prompt = args.system_prompt.unwrap_or_else(|| {
            "You are a focused subagent executing a scoped task. Be concise, accurate, and cite exact file paths, symbol names, and observed facts.".to_owned()
        });

        let result = self
            .spawner
            .run(
                SubagentSpec {
                    prompt: args.prompt,
                    system_prompt,
                    model_override,
                    thinking_override,
                    read_only,
                    allowed_tools,
                    max_steps,
                },
                ctx.cancel,
                &ctx.progress,
            )
            .await
            .map_err(|err| match err {
                CoreError::Cancelled => ToolError::Cancelled,
                CoreError::Tool(tool_err) => tool_err,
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
        ))
        .with_delegated_usage(result.usage))
    }
}

fn parse_effort_override(raw: &str) -> Result<ThinkingConfig, ToolError> {
    match raw.to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" => Ok(ThinkingConfig::disabled()),
        "low" => Ok(ThinkingConfig::adaptive(ReasoningEffort::Low)),
        "medium" | "med" => Ok(ThinkingConfig::adaptive(ReasoningEffort::Medium)),
        "high" => Ok(ThinkingConfig::adaptive(ReasoningEffort::High)),
        "xhigh" => Ok(ThinkingConfig::adaptive(ReasoningEffort::XHigh)),
        "max" => Ok(ThinkingConfig::adaptive(ReasoningEffort::Max)),
        other => Err(ToolError::InvalidInput {
            message: format!(
                "invalid effort '{other}'; expected one of: off, low, medium, high, xhigh, max"
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_effort_override_distinguishes_xhigh_and_max() {
        assert_eq!(
            parse_effort_override("xhigh").unwrap().effort,
            Some(ReasoningEffort::XHigh)
        );
        assert_eq!(
            parse_effort_override("max").unwrap().effort,
            Some(ReasoningEffort::Max)
        );
        assert!(!parse_effort_override("off").unwrap().is_enabled());
    }
}
