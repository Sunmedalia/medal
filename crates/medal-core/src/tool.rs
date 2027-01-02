//! 编译期强类型工具适配层（[`TypedTool`] + `schemars`）与 Prompt-Cache 友好的 [`ToolRegistry`]。
//!
//! # 设计要点
//! 1. **杜绝 Schema 与代码漂移**：实现 [`TypedTool`] 时，只需提供一个同时派生 `Deserialize` 与
//!    `JsonSchema` 的参数结构体 `Args`。[`TypedToolAdapter`] 在注册时自动生成 JSON Schema，
//!    运行时自动反序列化并把参数错误转换为可由模型自纠错的 `ToolError::InvalidInput`。
//! 2. **保障 Prompt Cache 稳定**：[`ToolRegistry`] 内部使用 [`BTreeMap`] 而非 `HashMap`，
//!    确保每次发给模型的 `tools` 定义严格按名称字典序稳定输出，不会因哈希随机种子触发缓存击穿。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use medal_protocol::{CapabilityKind, ConcurrencySafety, ToolSpec};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{CoreError, ToolError};
use crate::ports::{Tool, ToolContext, ToolOutput, ToolProvider};

/// 面向原生 Rust 工具开发者的强类型人体工学 Trait。
///
/// 借助 [`schemars::JsonSchema`]，参数结构体 `Self::Args` 同时作为 JSON Schema 来源与
/// 运行时强类型反序列化目标，彻底消除手写 Schema 与解析逻辑不一致的隐患。
#[async_trait]
pub trait TypedTool: Send + Sync {
    /// 强类型参数结构体，需同时实现 `DeserializeOwned` 与 `JsonSchema`。
    type Args: DeserializeOwned + JsonSchema + Send;

    /// 暴露给模型的全局唯一工具名。
    fn name(&self) -> &str;

    /// 面向模型的使用说明。
    fn description(&self) -> &str;

    /// 并发安全声明（供 [`crate::partition_tool_calls`] 自动并发/串行拆批）。
    fn concurrency(&self) -> ConcurrencySafety;

    /// 安全能力分类（供 [`crate::PolicyEngine`] 匹配权限规则）。
    fn capability(&self) -> CapabilityKind;

    /// 可选工具级最大超时看门狗上限；返回 `None` 时沿用运行时默认超时。
    fn max_timeout(&self) -> Option<Duration> {
        None
    }

    /// 按单次调用原始入参动态判定并发安全属性（默认沿用 [`TypedTool::concurrency`]）。
    fn concurrency_for(&self, _input: &Value) -> ConcurrencySafety {
        self.concurrency()
    }

    /// 接收已完成校验和反序列化的强类型参数并执行业务逻辑。
    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError>;
}

/// 适配器：将任意 [`TypedTool`] 零样板包装为 dyn-compatible [`Tool`]，并在构造时一次性缓存 Schema。
pub struct TypedToolAdapter<T: TypedTool> {
    inner: T,
    // 设计意图：Schema 生成只在工具注册时执行一次并缓存在 ToolSpec 中，避免每次模型调用重复反射构造。
    spec: ToolSpec,
}

impl<T: TypedTool> TypedToolAdapter<T> {
    /// 构造适配器并为 `T::Args` 生成 JSON Schema。
    pub fn new(inner: T) -> Result<Self, CoreError> {
        let root_schema = schemars::schema_for!(T::Args);
        let input_schema =
            serde_json::to_value(root_schema).map_err(|err| CoreError::SchemaGeneration {
                tool: inner.name().to_owned(),
                message: err.to_string(),
            })?;

        let spec = ToolSpec {
            name: inner.name().to_owned(),
            description: inner.description().to_owned(),
            input_schema,
            concurrency: inner.concurrency(),
            capability: inner.capability(),
        };

        Ok(Self { inner, spec })
    }
}

impl<T: TypedTool> fmt::Debug for TypedToolAdapter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedToolAdapter")
            .field("name", &self.spec.name)
            .field("concurrency", &self.spec.concurrency)
            .field("capability", &self.spec.capability)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl<T: TypedTool> Tool for TypedToolAdapter<T> {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn execute(&self, ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        // 设计意图：反序列化失败映射为模型可自纠错的 ToolError::InvalidInput，而非系统异常。
        let args: T::Args =
            serde_json::from_value(input).map_err(|err| ToolError::InvalidInput {
                message: format!("failed to parse arguments for '{}': {err}", self.spec.name),
            })?;
        self.inner.execute_typed(ctx, args).await
    }

    fn max_timeout(&self) -> Option<Duration> {
        self.inner.max_timeout()
    }

    fn concurrency_for(&self, input: &Value) -> ConcurrencySafety {
        self.inner.concurrency_for(input)
    }
}

#[derive(Clone)]
struct RegisteredTool {
    tool: Arc<dyn Tool>,
    heuristic_tokens: u64,
}

/// 以确定性字典序管理异构 [`Tool`] 实例的注册表。
///
/// 底层刻意选用 [`BTreeMap`] 而非 `HashMap`，确保 [`ToolRegistry::specs`] 在不同轮次和
/// 不同进程运行中始终输出完全一致的工具定义顺序，最大化命中 LLM Prompt Cache。
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, RegisteredTool>,
}

impl ToolRegistry {
    /// 创建空工具注册表。
    pub const fn new() -> Self {
        Self {
            tools: BTreeMap::new(),
        }
    }

    /// 注册一个 dyn [`Tool`]；若已存在同名工具则返回 [`CoreError::DuplicateTool`] 防止静默覆盖。
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<(), CoreError> {
        let spec = tool.spec();
        if spec.name.trim().is_empty() {
            return Err(CoreError::Config {
                message: "tool name must not be empty".to_owned(),
            });
        }
        if self.tools.contains_key(&spec.name) {
            return Err(CoreError::DuplicateTool { name: spec.name });
        }
        let heuristic_tokens =
            crate::context::HeuristicTokenEstimator::estimate_tool_spec_tokens(&spec);
        self.tools.insert(
            spec.name,
            RegisteredTool {
                tool,
                heuristic_tokens,
            },
        );
        Ok(())
    }

    /// 注册或显式覆盖同名工具，返回被替换的旧实例（如有）。
    pub fn upsert(&mut self, tool: Arc<dyn Tool>) -> Option<Arc<dyn Tool>> {
        let spec = tool.spec();
        let heuristic_tokens =
            crate::context::HeuristicTokenEstimator::estimate_tool_spec_tokens(&spec);
        self.tools
            .insert(
                spec.name,
                RegisteredTool {
                    tool,
                    heuristic_tokens,
                },
            )
            .map(|entry| entry.tool)
    }

    /// 自动包装并注册一个强类型 [`TypedTool`]。
    pub fn register_typed<T: TypedTool + 'static>(&mut self, tool: T) -> Result<(), CoreError> {
        let adapter = TypedToolAdapter::new(tool)?;
        self.register(Arc::new(adapter))
    }

    /// 从动态 [`ToolProvider`]（如工具包或 MCP Server）拉取并原子性批量注册工具，返回新增数量。
    pub async fn register_provider(
        &mut self,
        provider: &dyn ToolProvider,
    ) -> Result<usize, CoreError> {
        let tools = provider.list_tools().await?;
        let mut seen = BTreeSet::new();
        let mut named = Vec::with_capacity(tools.len());

        for tool in tools {
            let spec = tool.spec();
            if spec.name.trim().is_empty() {
                return Err(CoreError::Config {
                    message: "tool name must not be empty".to_owned(),
                });
            }
            if self.tools.contains_key(&spec.name) || !seen.insert(spec.name.clone()) {
                return Err(CoreError::DuplicateTool { name: spec.name });
            }
            let heuristic_tokens =
                crate::context::HeuristicTokenEstimator::estimate_tool_spec_tokens(&spec);
            named.push((
                spec.name,
                RegisteredTool {
                    tool,
                    heuristic_tokens,
                },
            ));
        }

        let count = named.len();
        for (name, entry) in named {
            self.tools.insert(name, entry);
        }
        Ok(count)
    }

    /// 按精确名称查找已注册工具。
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).map(|entry| Arc::clone(&entry.tool))
    }

    /// 判断指定名称的工具是否已注册。
    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// 返回当前已注册工具总数。
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// 若未注册任何工具则返回 `true`。
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// 以确定性字典序返回全部工具规格（保证 Prompt Cache 前缀稳定）。
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|entry| entry.tool.spec()).collect()
    }

    /// 预计算的全部注册工具规格启发式 Token 总和（避免每步重复克隆并遍历 JSON Schema）。
    pub(crate) fn heuristic_specs_tokens(&self) -> u64 {
        self.tools.values().fold(0u64, |acc, entry| {
            acc.saturating_add(entry.heuristic_tokens)
        })
    }

    /// 按白名单裁剪生成受限子注册表（零工具复制，仅克隆 `Arc` 引用）。
    ///
    /// 典型用途：派生 Subagent 时仅授予只读工具集，实现最小权限隔离。
    #[must_use]
    pub fn scoped(&self, allowed_names: &BTreeSet<String>) -> Self {
        let tools = self
            .tools
            .iter()
            .filter(|(name, _)| allowed_names.contains(*name))
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect();
        Self { tools }
    }
}

impl fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.tools.keys().map(String::as_str).collect();
        f.debug_struct("ToolRegistry")
            .field("tools", &names)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use medal_protocol::{SessionId, ToolCallId, TurnId};
    use schemars::JsonSchema;
    use serde::Deserialize;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::error::SandboxError;
    use crate::ports::{CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProgressSender};

    struct DummySandbox;

    #[async_trait]
    impl ExecutionSandbox for DummySandbox {
        fn validate_path(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
            Ok(path.to_path_buf())
        }

        async fn exec(
            &self,
            _spec: CommandSpec,
            _cancel: CancellationToken,
        ) -> Result<CommandOutput, SandboxError> {
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
            })
        }
    }

    #[derive(Debug, Deserialize, JsonSchema)]
    struct EchoArgs {
        /// 需要回显的文本。
        message: String,
        #[serde(default)]
        uppercase: bool,
    }

    struct EchoTool {
        tool_name: String,
    }

    #[async_trait]
    impl TypedTool for EchoTool {
        type Args = EchoArgs;

        fn name(&self) -> &str {
            &self.tool_name
        }

        fn description(&self) -> &'static str {
            "Echoes a message."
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
            let out = if args.uppercase {
                args.message.to_uppercase()
            } else {
                args.message
            };
            Ok(ToolOutput::text(out))
        }
    }

    fn test_ctx() -> ToolContext {
        ToolContext {
            session_id: SessionId::new(),
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("call_1").unwrap(),
            workspace_root: PathBuf::from("/tmp"),
            sandbox: Arc::new(DummySandbox),
            cancel: CancellationToken::new(),
            progress: ProgressSender::noop(),
            user_question: None,
        }
    }

    #[tokio::test]
    async fn typed_tool_generates_schema_and_validates_args() {
        let mut registry = ToolRegistry::new();
        registry
            .register_typed(EchoTool {
                tool_name: "zeta".to_owned(),
            })
            .unwrap();
        registry
            .register_typed(EchoTool {
                tool_name: "alpha".to_owned(),
            })
            .unwrap();

        // 验证 BTreeMap 带来的确定性字典序输出（保障 Prompt Cache 稳定）
        let spec_names: Vec<String> = registry.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(spec_names, vec!["alpha", "zeta"]);

        let tool = registry.get("alpha").unwrap();
        let schema = tool.spec().input_schema;
        assert!(schema["properties"]["message"].is_object());

        let ok_out = tool
            .execute(test_ctx(), json!({ "message": "hello", "uppercase": true }))
            .await
            .unwrap();
        assert_eq!(ok_out.preview(50), "HELLO");

        let bad_err = tool
            .execute(test_ctx(), json!({ "wrong": 123 }))
            .await
            .unwrap_err();
        assert!(matches!(bad_err, ToolError::InvalidInput { .. }));
        assert!(bad_err.is_model_recoverable());
    }

    #[test]
    fn duplicate_registration_is_rejected_and_scoping_works() {
        let mut registry = ToolRegistry::new();
        registry
            .register_typed(EchoTool {
                tool_name: "read".to_owned(),
            })
            .unwrap();
        registry
            .register_typed(EchoTool {
                tool_name: "write".to_owned(),
            })
            .unwrap();

        let dup = registry.register_typed(EchoTool {
            tool_name: "read".to_owned(),
        });
        assert!(matches!(dup, Err(CoreError::DuplicateTool { .. })));

        let allowed = BTreeSet::from(["read".to_owned()]);
        let child = registry.scoped(&allowed);
        assert_eq!(child.len(), 1);
        assert!(child.contains("read"));
        assert!(!child.contains("write"));
    }

    struct BatchProvider {
        names: Vec<&'static str>,
    }

    #[async_trait]
    impl ToolProvider for BatchProvider {
        fn name(&self) -> &'static str {
            "batch-provider"
        }

        async fn list_tools(&self) -> Result<Vec<Arc<dyn Tool>>, CoreError> {
            let mut out: Vec<Arc<dyn Tool>> = Vec::with_capacity(self.names.len());
            for name in &self.names {
                let adapter = TypedToolAdapter::new(EchoTool {
                    tool_name: (*name).to_owned(),
                })?;
                out.push(Arc::new(adapter));
            }
            Ok(out)
        }
    }

    #[tokio::test]
    async fn register_provider_is_atomic_on_conflict_and_rejects_empty_names() {
        let mut registry = ToolRegistry::new();
        assert!(matches!(
            registry.register_typed(EchoTool {
                tool_name: "   ".to_owned(),
            }),
            Err(CoreError::Config { .. })
        ));

        registry
            .register_typed(EchoTool {
                tool_name: "existing".to_owned(),
            })
            .unwrap();

        let conflict_existing = BatchProvider {
            names: vec!["fresh_a", "existing"],
        };
        assert!(matches!(
            registry.register_provider(&conflict_existing).await,
            Err(CoreError::DuplicateTool { name }) if name == "existing"
        ));
        assert!(!registry.contains("fresh_a"));
        assert_eq!(registry.len(), 1);

        let conflict_internal = BatchProvider {
            names: vec!["fresh_b", "fresh_b"],
        };
        assert!(matches!(
            registry.register_provider(&conflict_internal).await,
            Err(CoreError::DuplicateTool { name }) if name == "fresh_b"
        ));
        assert!(!registry.contains("fresh_b"));
        assert_eq!(registry.len(), 1);
    }
}
