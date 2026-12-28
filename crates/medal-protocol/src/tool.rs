//! 工具规格描述、并发安全声明、能力分类与单次调用结构。
//!
//! # 设计要点
//! 每个工具在注册时静态声明两个正交元数据：
//! - [`ConcurrencySafety`]：供调度器自动识别连续只读并发批次与写操作因果屏障；
//! - [`CapabilityKind`]：供策略引擎按能力维度配置 `Allow` / `Ask` / `Deny` 规则，无需硬编码工具名。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::ToolCallId;

/// 声明工具是否允许与其他只读工具并发执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencySafety {
    /// 无副作用的只读/查询工具；调度器可将连续出现的只读调用自动合并并发执行。
    ReadOnlyParallel,
    /// 会修改文件系统、外部状态或执行进程的变更工具；作为因果顺序屏障严格串行执行。
    MutatingSerial,
}

/// 工具声明的高层安全能力分类，用于策略引擎细粒度鉴权。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
    /// 纯内存计算，无任何外部副作用。
    Pure,
    /// 工作区内的只读文件或元数据访问。
    FsRead,
    /// 工作区内的文件写入、编辑或删除。
    FsWrite,
    /// 启动操作系统子进程或 Shell 命令。
    ProcessExec,
    /// 发起外部网络请求。
    Network,
    /// 通过 Model Context Protocol（MCP）接入的外部远端工具。
    McpExternal,
    /// 派生隔离的子代理（Subagent）会话。
    Subagent,
}

/// 与具体实现解耦的工具规格元数据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// 暴露给模型的全局唯一工具名。
    pub name: String,
    /// 面向模型的使用说明，指导何时以及如何调用该工具。
    pub description: String,
    /// 描述合法 `input` 结构的 JSON Schema（通常由 `TypedTool` 自动生成）。
    pub input_schema: Value,
    /// 并发安全属性，决定调度器是否并行化。
    pub concurrency: ConcurrencySafety,
    /// 安全能力类别，决定默认审批策略。
    pub capability: CapabilityKind,
}

/// 模型单次响应中发出的一条具体工具调用请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// 厂商分配的调用关联 ID。
    pub id: ToolCallId,
    /// 目标工具名。
    pub name: String,
    /// 模型生成的原始 JSON 参数。
    pub input: Value,
}
