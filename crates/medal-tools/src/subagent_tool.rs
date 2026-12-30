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

/// 外层 `ToolPipeline` 的保底看门狗上限（24 小时）；子代理自身的实际墙钟限时由
/// [`SubagentSpec::timeout`] 与 [`SubagentSpawner::default_timeout`] 精确执行并支持超时总结。
const SUBAGENT_PIPELINE_WATCHDOG_SECS: u64 = 86_400;
/// 当操作员显式允许无限制默认超时时，单次模型请求可指定的最大正数超时上限（24 小时）。
const MAX_SUBAGENT_TIMEOUT_SECS: u64 = SUBAGENT_PIPELINE_WATCHDOG_SECS;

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
    /// Optional maximum reasoning steps for the child agent (default: unlimited; `0` also means unlimited).
    #[serde(default)]
    pub max_steps: Option<usize>,
    /// Optional wall-clock timeout in seconds (defaults to operator cap, cannot exceed or disable an operator-configured timeout).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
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
        "Delegate a focused sub-task to an isolated child agent. Defaults to read_only=true so multiple research subagents run in parallel safely; supports optional model/effort overrides, unlimited steps by default, and configurable timeout_secs."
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
        Some(Duration::from_secs(SUBAGENT_PIPELINE_WATCHDOG_SECS))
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
        let max_steps = normalize_max_steps(args.max_steps);
        let (default_timeout, timeout) =
            resolve_timeout_fields(self.spawner.default_timeout, args.timeout_secs)?;
        let spawner = self.spawner.clone().with_default_timeout(default_timeout);

        let system_prompt = args.system_prompt.unwrap_or_else(|| {
            "You are a focused subagent executing a scoped task. Be concise, accurate, and cite exact file paths, symbol names, and observed facts.".to_owned()
        });

        let result = spawner
            .run(
                SubagentSpec {
                    prompt: args.prompt,
                    system_prompt,
                    model_override,
                    thinking_override,
                    read_only,
                    allowed_tools,
                    max_steps,
                    timeout,
                },
                ctx.cancel,
                &ctx.progress,
            )
            .await
            .map_err(map_subagent_error)?;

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

fn normalize_max_steps(raw: Option<usize>) -> Option<usize> {
    raw.filter(|&steps| steps > 0)
}

/// 将模型传入的 `timeout_secs` 映射为 `(子派生器 default_timeout, SubagentSpec::timeout)`：
/// - 当操作员配置了 `default_timeout = Some(cap)`（非零）时，`cap` 为硬天花板：
///   - `None`：继承 `Some(cap)`；
///   - `Some(0)`：拒绝（模型绝不能通过 `timeout_secs = 0` 禁用操作员配置的超时上限）；
///   - `Some(n)`：钳位至 `Duration::from_secs(n).min(cap)`，防止通过 `86400` 等超大值绕过上限。
/// - 当操作员显式选择无限超时（`default_timeout = None`）时：
///   - `None` / `Some(0)`：无超时上限；
///   - `Some(n)`：允许指定正数超时（上限 `MAX_SUBAGENT_TIMEOUT_SECS`）。
fn resolve_timeout_fields(
    default_timeout: Option<Duration>,
    raw_secs: Option<u64>,
) -> Result<(Option<Duration>, Option<Duration>), ToolError> {
    let operator_cap = default_timeout.filter(|d| !d.is_zero());
    match (operator_cap, raw_secs) {
        (Some(cap), None) => Ok((Some(cap), None)),
        (Some(_), Some(0)) => Err(ToolError::InvalidInput {
            message: "cannot disable operator-configured subagent timeout with timeout_secs=0; omit timeout_secs to use the configured limit or specify a positive duration within the limit".to_owned(),
        }),
        (Some(cap), Some(secs)) => {
            let clamped = Duration::from_secs(secs.min(MAX_SUBAGENT_TIMEOUT_SECS)).min(cap);
            Ok((Some(cap), Some(clamped)))
        }
        (None, None | Some(0)) => Ok((None, None)),
        (None, Some(secs)) => Ok((
            None,
            Some(Duration::from_secs(secs.min(MAX_SUBAGENT_TIMEOUT_SECS))),
        )),
    }
}

fn map_subagent_error(err: CoreError) -> ToolError {
    match err {
        CoreError::Cancelled => ToolError::Cancelled,
        CoreError::Tool(ToolError::ExecutionFailed { message }) => {
            ToolError::ExecutionFailed { message }
        }
        other => ToolError::ExecutionFailed {
            message: format!("subagent failed: {other}"),
        },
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

    #[test]
    fn map_subagent_error_isolates_internal_and_other_failures_from_parent_turn() {
        assert!(matches!(
            map_subagent_error(CoreError::Cancelled),
            ToolError::Cancelled
        ));
        assert!(matches!(
            map_subagent_error(CoreError::Tool(ToolError::Internal {
                message: "child boom".to_owned(),
            })),
            ToolError::ExecutionFailed { message } if message.contains("child boom")
        ));
        assert!(matches!(
            map_subagent_error(CoreError::Tool(ToolError::ExecutionFailed {
                message: "child tool failed".to_owned(),
            })),
            ToolError::ExecutionFailed { message } if message == "child tool failed"
        ));
        assert!(matches!(
            map_subagent_error(CoreError::Config {
                message: "bad model".to_owned(),
            }),
            ToolError::ExecutionFailed { message } if message.contains("bad model")
        ));
    }

    #[test]
    fn normalize_max_steps_and_timeout_enforce_operator_cap() {
        assert_eq!(normalize_max_steps(None), None);
        assert_eq!(normalize_max_steps(Some(0)), None);
        assert_eq!(normalize_max_steps(Some(15)), Some(15));

        let operator_600 = Some(Duration::from_secs(600));
        // 省略 timeout_secs -> 继承操作员上限
        assert_eq!(
            resolve_timeout_fields(operator_600, None).unwrap(),
            (operator_600, None)
        );
        // 缩短超时 -> 允许
        assert_eq!(
            resolve_timeout_fields(operator_600, Some(120)).unwrap(),
            (operator_600, Some(Duration::from_secs(120)))
        );
        // 试图通过 86400 放大超时 -> 钳位到操作员上限 600s
        assert_eq!(
            resolve_timeout_fields(operator_600, Some(86_400)).unwrap(),
            (operator_600, Some(Duration::from_secs(600)))
        );
        // 试图通过 timeout_secs=0 禁用操作员超时 -> 必须拒绝
        assert!(matches!(
            resolve_timeout_fields(operator_600, Some(0)),
            Err(ToolError::InvalidInput { .. })
        ));

        // 当操作员显式配置 default_timeout=None（无上限）时，允许 0 与正数（受 24h 上限保护）
        assert_eq!(resolve_timeout_fields(None, None).unwrap(), (None, None));
        assert_eq!(resolve_timeout_fields(None, Some(0)).unwrap(), (None, None));
        assert_eq!(
            resolve_timeout_fields(None, Some(300)).unwrap(),
            (None, Some(Duration::from_secs(300)))
        );
        assert_eq!(
            resolve_timeout_fields(None, Some(999_999)).unwrap(),
            (None, Some(Duration::from_secs(MAX_SUBAGENT_TIMEOUT_SECS)))
        );
    }
}
