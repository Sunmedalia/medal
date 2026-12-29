//! 带因果写屏障的纯函数工具并发拆批调度器（`Functional Core`）。
//!
//! # 设计要点
//! 若模型单步响应中按顺序发出：`[read A, read B, edit C, read D, read E]`：
//! - **绝不能**把所有只读调用整体提前到 `edit C` 之前并行，否则 `read D` / `read E` 会读到
//!   修改前的陈旧文件内容，破坏模型预期的因果顺序；
//! - 本算法按**最大连续只读区间**切分，产出：
//!   `Parallel([read A, read B]) → Serial(edit C) → Parallel([read D, read E])`。
//!   既充分释放只读并发性能，又严格守住每个变更操作的顺序屏障。

use medal_protocol::{ConcurrencySafety, ToolCall};

use crate::tool::ToolRegistry;

/// [`partition_tool_calls`] 产出的执行调度单元。
#[derive(Debug, Clone, PartialEq)]
pub enum ExecutionBatch {
    /// 两个及以上连续的只读安全调用，由运行时通过 `join_all` 并发执行。
    Parallel(Vec<ToolCall>),
    /// 严格串行执行的单个调用（变更操作、未知工具，或单独出现的单次只读调用）。
    Serial(ToolCall),
}

/// 纯函数：将模型输出的有序 [`ToolCall`] 列表拆分为保序的并发/串行执行批次。
///
/// 遇到未在 `registry` 中注册的未知工具名时，采用 Fail-Safe 策略归入 [`ExecutionBatch::Serial`]。
pub fn partition_tool_calls(calls: Vec<ToolCall>, registry: &ToolRegistry) -> Vec<ExecutionBatch> {
    let mut batches = Vec::new();
    let mut read_buffer: Vec<ToolCall> = Vec::new();

    for call in calls {
        let is_read_only = registry.get(&call.name).is_some_and(|tool| {
            tool.concurrency_for(&call.input) == ConcurrencySafety::ReadOnlyParallel
        });

        if is_read_only {
            read_buffer.push(call);
        } else {
            // 遇到变更操作或未知工具：先冲刷之前的连续只读批次，再插入串行屏障
            flush_read_buffer(&mut read_buffer, &mut batches);
            batches.push(ExecutionBatch::Serial(call));
        }
    }

    flush_read_buffer(&mut read_buffer, &mut batches);
    batches
}

fn flush_read_buffer(buffer: &mut Vec<ToolCall>, batches: &mut Vec<ExecutionBatch>) {
    match buffer.len() {
        0 => {}
        // 设计意图：单个只读调用直接作为 Serial 执行，省去无意义的 Vec/join_all 调度开销。
        1 => {
            if let Some(single) = buffer.pop() {
                batches.push(ExecutionBatch::Serial(single));
            }
        }
        _ => {
            batches.push(ExecutionBatch::Parallel(std::mem::take(buffer)));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use medal_protocol::{CapabilityKind, ToolCallId, ToolSpec};
    use serde_json::{Value, json};

    use super::*;
    use crate::error::ToolError;
    use crate::ports::{Tool, ToolContext, ToolOutput};

    struct StubTool {
        name: String,
        concurrency: ConcurrencySafety,
    }

    #[async_trait]
    impl Tool for StubTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.clone(),
                description: String::new(),
                input_schema: json!({}),
                concurrency: self.concurrency,
                capability: CapabilityKind::Pure,
            }
        }

        async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: ToolCallId::new(id).unwrap(),
            name: name.to_owned(),
            input: json!({}),
        }
    }

    #[test]
    fn partitions_contiguous_reads_around_mutating_barriers() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(StubTool {
            name: "read".to_owned(),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
        }))
        .unwrap();
        reg.register(Arc::new(StubTool {
            name: "edit".to_owned(),
            concurrency: ConcurrencySafety::MutatingSerial,
        }))
        .unwrap();

        let calls = vec![
            call("1", "read"),
            call("2", "read"),
            call("3", "edit"),
            call("4", "read"),
            call("5", "unknown_tool"),
            call("6", "read"),
            call("7", "read"),
        ];

        let batches = partition_tool_calls(calls, &reg);
        assert_eq!(batches.len(), 5);

        assert!(matches!(&batches[0], ExecutionBatch::Parallel(v) if v.len() == 2));
        assert!(matches!(&batches[1], ExecutionBatch::Serial(c) if c.id.as_str() == "3"));
        assert!(matches!(&batches[2], ExecutionBatch::Serial(c) if c.id.as_str() == "4"));
        assert!(matches!(&batches[3], ExecutionBatch::Serial(c) if c.id.as_str() == "5"));
        assert!(matches!(&batches[4], ExecutionBatch::Parallel(v) if v.len() == 2));
    }

    struct DynamicTool;

    #[async_trait]
    impl Tool for DynamicTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "dyn_subagent".to_owned(),
                description: String::new(),
                input_schema: json!({}),
                concurrency: ConcurrencySafety::MutatingSerial,
                capability: CapabilityKind::Subagent,
            }
        }

        fn concurrency_for(&self, input: &Value) -> ConcurrencySafety {
            if input.get("read_only").and_then(Value::as_bool) == Some(false) {
                ConcurrencySafety::MutatingSerial
            } else {
                ConcurrencySafety::ReadOnlyParallel
            }
        }

        async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    #[test]
    fn partitions_dynamic_per_call_concurrency() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(DynamicTool)).unwrap();

        let calls = vec![
            ToolCall {
                id: ToolCallId::new("a").unwrap(),
                name: "dyn_subagent".to_owned(),
                input: json!({"prompt": "one"}),
            },
            ToolCall {
                id: ToolCallId::new("b").unwrap(),
                name: "dyn_subagent".to_owned(),
                input: json!({"prompt": "two", "read_only": true}),
            },
            ToolCall {
                id: ToolCallId::new("c").unwrap(),
                name: "dyn_subagent".to_owned(),
                input: json!({"prompt": "three", "read_only": false}),
            },
        ];

        let batches = partition_tool_calls(calls, &reg);
        assert_eq!(batches.len(), 2);
        assert!(matches!(&batches[0], ExecutionBatch::Parallel(v) if v.len() == 2));
        assert!(matches!(&batches[1], ExecutionBatch::Serial(c) if c.id.as_str() == "c"));
    }
}
