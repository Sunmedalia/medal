# medal 架构设计与 Rust 工程研读指南（中文详版）

> 可视化架构图：[architecture.excalidraw](architecture.excalidraw)  
> 英文精简规格：[design.md](design.md)

本文档面向希望深入理解 **生产级 Rust AI Agent Harness** 架构与代码设计的开发者，系统阐述 `medal` 的分层思想、核心权衡（Trade-offs）、Rust 工程惯用法，以及 M1 阶段代码的推荐阅读路线。

---

## 一、项目定位与核心目标

`medal` 是一个采用 **Rust Edition 2024** 构建的生产级、可扩展 **AI Agent Harness（智能体运行时内核）**：

- **形态**：`Core Library + CLI`。内核（`medal-core`）保持领域无关、可嵌入任意 Rust 应用；外层通过可插拔工具包（`medal-tools`）与共享装配层（`medal-bootstrap`）开箱即用地提供 Coding Agent 能力。
- **核心特质**：高内聚低耦合、严格无环分层、编译期类型安全、确定性可回放测试、天然承载五大高阶能力（权限审批与 OS 沙箱、上下文自动压缩与 Prompt Cache 优化、Hooks 与可观测性、MCP 工具生态、Subagent 子代理委派）。

---

## 二、为什么这样设计？—— 六大关键架构决策剖析

大多数 Agent 项目做到中后期代码失控，通常不是因为功能复杂，而是早期选错了核心原语。`medal` 在设计之初就用 **6 个关键决策** 提前规避了常见架构陷阱：

### 决策 1：事实与视图分离（Event-Sourced DAG ≠ Prompt Context）

- **常见反模式**：在内存里维护一个 `Vec<Message>`，上下文超长时直接 `messages.drain(..)` 删掉旧消息或原地替换成摘要。
  - **恶果**：丢失原始审计记录；无法重放历史；无法从某个中间节点“分叉（Fork）”探索另一种方案；每次滑动裁剪头部都会破坏 LLM 的 Prompt Cache 前缀。
- **`medal` 的解法**：
  - **事实层（[`SessionState`](../crates/medal-core/src/state.rs)）**：采用只追加（Append-Only）的树形事件日志 DAG。每条 `SessionEntry` 携带 `id` 和 `parent_id`，**永不原地修改**。切换分支只需把 `head` 指针拨回任意历史节点（`fork_to`）。
  - **视图层（[`ContextProjector`](../crates/medal-core/src/context/mod.rs)）**：之前的压缩历史保留在 DAG。每次投影按活跃分支最新检查点的 `covers_up_to` 定位保留范围，只收集该范围的条目引用。滑动压缩时，检查点写入之前仍可能有需要保留的消息。摘要中的任务列表取覆盖范围内最后一次更新。主请求和压缩缓存前缀共用消息构建逻辑。参见[长会话基准](long-session-performance.zh-CN.md)。

### 决策 2：协议驱动控制面（`Command` / `AgentEvent` 双向解耦）

- **常见反模式**：在 Agent 主循环里直接 `println!` 打字、用 `stdin` 阻塞等用户输入 `y/n`。
  - **恶果**：内核与终端死死耦合，永远无法作为库嵌入，无法改成 TUI / Web 服务，也无法编写毫秒级自动化测试。
- **`medal` 的解法**：
  - 核心引擎只通过 `Command`（上行指令：`Prompt` / `Steer` / `Cancel` / `ApproveTool` / `Compact` / `Fork` / `Shutdown`）与 `AgentEvent`（下行无损事件流）与外界通信。
  - **架构红利**：CLI、未来 TUI、HTTP/WS Daemon、确定性测试框架、乃至 **Subagent 子代理** 都是同一套控制协议的消费者。派生子代理时直接复用同一个 `SessionRuntime`，零特殊引擎代码。

### 决策 3：严格依赖倒置（DIP）+ 无环 Workspace DAG

[应用层与控制面](architecture-roadmap.zh-CN.md) 记录了热重载、同步确认与分叉恢复规则。应用层和终端层均直接依赖 Core 与 Protocol，具体适配器由 CLI 注入。

```text
Layer 5（终端客户端） : medal-cli ──► 参数、交互、渲染与命令分发
Layer 4（默认装配）   : medal-bootstrap ──► 配置解析、审批器、模型、工具、存储与沙箱
                           │
Layer 3（应用与展示） : medal-app（会话恢复与历史、模型与凭据选择、命令工作流、运行时控制） | medal-tui（终端交互与渲染）
                           │  （消费 Core 控制面与 Protocol，彼此无横向依赖）
Layer 2 & 3（外设层） : medal-provider | medal-store | medal-sandbox | medal-tools
                           │  （彼此零依赖，全部向内实现 Port Traits，支持并行编译与随时替换）
                           ▼
Layer 1（执行内核）   : medal-core（左：Imperative Shell 异步编排 ｜ 右：Functional Core 纯函数）
                           │
Layer 0（纯协议层）   : medal-protocol（仅 serde/uuid/thiserror，零 tokio/HTTP/文件系统）
```

- **为什么 `medal-tools` 不直接依赖 `medal-sandbox`？**  
  因为 `medal-core` 定义了 `ExecutionSandbox` Port Trait，`medal-tools`（如 `shell_exec`、`read_file`）只通过 `ToolContext.sandbox` 面向接口编程，具体的 macOS Seatbelt / Linux Bubblewrap（`bwrap`）/ 测试用 `NoopSandbox` 在`medal-bootstrap` 装配注入。这样任意工具在单测中都可以零成本替换沙箱。
- **为什么 `medal-protocol` 独立成最底层 Crate？**  
  它不引入 `tokio`、`reqwest` 等重型运行时依赖，未来无论是写轻量 SDK、WASM 前端，还是跨进程 RPC 网关，都可以直接复用协议数据结构。

### 决策 4：Functional Core, Imperative Shell（纯函数内核 + 薄异步外壳）

在 `medal-core` 内部严格划清“无 I/O 纯逻辑”与“有副作用异步编排”的边界：

- **Functional Core（纯同步、零 I/O、零锁）**：
  - `SessionState::apply` / `active_branch` / `fork_to`（DAG 演进与分支遍历）
  - `ContextProjector::project`（检查点投影与 Token 预算评估）
  - `PolicyEngine::evaluate`（可组合 `Policy` 策略链 + 分级 `PolicyMode` Bypass）
  - `partition_tool_calls`（工具读写并发拆批）
  - **收益**：全部逻辑 100% 确定性，单测毫秒级跑完，零竞态、零 flaky。
- **Imperative Shell（M2 已实现）**：
  - `AgentRuntime` Actor、`ToolPipeline`（6 步统一工具管线）、`ApprovalBroker`、`truncation`、`compaction`、`SubagentSpawner`——只负责胶水编排、流式转发、取消信号与重试，不包含复杂业务规则。

### 决策 5：工具系统的三大巧思（`TypedTool` + `BTreeMap` + 因果屏障并发）

1. **编译期防 Schema 漂移（`TypedTool` + `schemars`）**：  
   所有 Rust 工具只需定义强类型 `struct Args` 并 `#[derive(Deserialize, JsonSchema)]`。JSON Schema 生成与运行时反序列化共享同一个结构体，彻底杜绝“文档 Schema 和代码解析对不上”的经典 Bug。
2. **`BTreeMap` 替代 `HashMap` 保障 Prompt Cache 命中率**：  
   Rust 的 `HashMap` 默认使用随机种子（RandomState），每次进程启动遍历顺序不同。如果直接序列化 `HashMap` 里的工具列表发给 LLM，会导致 Prompt 前缀每次哈希变化、Prompt Cache 频繁失效。`ToolRegistry` 使用 `BTreeMap` 保证工具定义永远按字典序**字节级确定性输出**。
3. **因果屏障并发拆批（`partition_tool_calls`）**：  
   若模型一轮发出 `[read A, read B, edit C, read D, read E]`：
   - 朴素做法把所有 read 提到 edit 前面并行，会导致 `read D` 读到 `edit C` 修改前的**脏数据**！
   - `medal` 按**最大连续只读区间**拆分为：`Parallel([A, B]) → Serial(C) → Parallel([D, E])`。既吃满只读并发红利，又严格守住写操作的因果顺序屏障；遇到未注册的未知工具默认降级为 `Serial`（Fail-Safe）。

### 决策 6：分层错误模型与 Fail-Closed 权限安全

- **库层零 `anyhow`**：所有库 crate 使用 `thiserror` 精确建模错误语义：
  - `ProviderError` 显式区分**可重试**（`RateLimited` / `Transient`）、**触发自动压缩**（`ContextOverflow`）与**致命错误**（`Authentication` / `InvalidRequest`）。
  - `ToolError` 显式区分**模型可自纠错错误**（参数错、文件不存在、策略拒绝、超时 → 封装为 `ToolResult { is_error: true }` 喂回模型）与**控制流/系统故障**（`Cancelled`、`Internal` → 上抛中断）。
- **可组合 `Policy` 策略链与分级 Bypass（开闭原则 + Fail-Closed 红线）**：
  - **面向 `Policy` Trait 扩展**：任何新策略（如敏感路径 `ProtectedPathPolicy`、Shell 白名单/黑名单 `ShellPrefixPolicy`、成本限流或第三方企业鉴权）只需实现 `Policy`，不关心的工具返回 `PolicyVerdict::Abstain`，通过 `push_policy` / `prepend_policy` 即插即用。
  - **上下文感知 + 硬红线分层**：`PolicyContext` 传入完整工具入参 `input`、工作区与子代理标识；`PolicyVerdict::HardDeny` 将绝对安全红线（如 `.env` / 私钥写保护、`rm -rf /`、子代理套娃）与普通软 `Deny` 分开。
  - **分级 `PolicyMode` 与审计留痕**：支持 `Plan`、`Standard`、`AutoEdit`（自动放行文件读写）、`BypassApprovals`（`auto`，在沙箱内跳过 `Ask` 但保留软 `Deny` 与 `HardDeny`）、`Yolo`（关闭 OS 沙箱并跳过 `Ask` 与软 `Deny`，但 `HardDeny` 仍不可绕过），并可通过 `Command::SetPolicyMode` 动态切换，写入 `EntryPayload::PolicyModeChanged` 审计日志。
  - **Subagent 自动收紧（`tighten_for_subagent`）**：子代理继承策略链的同时重置 `PolicyMode::Standard`、清空会话级放行、前置 `DenyNestedSubagentPolicy`，并开启 `non_interactive` 把残留 `Ask` 全部转为 `Deny`。

---

## 三、Rust 工程质量门禁说明

根 [Cargo.toml](../Cargo.toml) 与 [clippy.toml](../clippy.toml) 启用了严格的生产级静态检查：

| 规则 | 含义与用意 |
| --- | --- |
| `edition = "2024"`, `resolver = "3"` | 使用最新 Rust 2024 特性（如 `let-chains`）与新版依赖解析器 |
| `unsafe_code = "forbid"` | 全工作空间禁止不安全代码，保证内存安全 |
| `unwrap_used` / `expect_used` / `panic` = `"deny"` | 生产库代码**零隐式 panic**，所有失败路径必须显式返回 `Result`（测试代码通过 `clippy.toml` 放行） |
| `clippy::pedantic = "warn"` + `-D warnings` | 强制代码符合高标准 Rust 惯用法（如 `#[must_use]`、零多余分配 `write!`、精确文档反引号等） |
| `missing_debug_implementations = "warn"` | 所有公开类型强制可 `Debug` 打印，便于日志与排查 |
| `#[non_exhaustive]` | 所有公共协议枚举预留未来扩展空间，不破坏外部调用方 `match` 兼容性 |

---

## 四、代码推荐阅读路线（M1 + M2）

如果你打算逐个文件精读代码，建议按**由底向上、由纯数据到异步编排**的顺序阅读：

### 第一站：`crates/medal-protocol`（纯数据与协议，约 5 分钟读完）
1. [id.rs](../crates/medal-protocol/src/id.rs)  
   - **看点**：如何用声明式宏 `define_uuid_id!` 零样板生成 `SessionId` / `EntryId` / `TurnId`（底层时间有序 `UUIDv7`），同时为什么 `ToolCallId` 必须包装 `String` 而非 `Uuid`。
2. [message.rs](../crates/medal-protocol/src/message.rs)  
   - **看点**：`#[serde(tag = "type", rename_all = "snake_case")]` 内部标签枚举如何优雅统一文本、带加密签名的 `Thinking`、`ToolUse` 与 `ToolResult`；`TokenUsage` 如何用 `saturating_add` 防止整数溢出。
3. [tool.rs](../crates/medal-protocol/src/tool.rs) & [policy.rs](../crates/medal-protocol/src/policy.rs)  
   - **看点**：工具声明的 `ConcurrencySafety` 与 `CapabilityKind` 元数据，以及 `PolicyDecision`（引擎判定）与 `ApprovalDecision`（人类审批）的职责区分。
4. [session.rs](../crates/medal-protocol/src/session.rs) & [control.rs](../crates/medal-protocol/src/control.rs)  
   - **看点**：事件溯源节点 `SessionEntry`（带 `schema_version` 与 `parent_id`）以及完整的 `Command` / `AgentEvent` 双向控制面定义。

### 第二站：`crates/medal-core`（端口抽象与纯函数内核，约 15 分钟读完）
5. [error.rs](../crates/medal-core/src/error.rs)  
   - **看点**：如何用 `thiserror` 构建分层错误树，并通过 `is_retryable()`、`is_context_overflow()`、`is_model_recoverable()` 把业务恢复语义编码进类型方法里。
6. [ports.rs](../crates/medal-core/src/ports.rs)  
   - **看点**：6 大 dyn-compatible 异步 Port Trait 的完整签名；重点留意 `BoxStream`、`ProgressSender`（有界 `try_send` 永不阻塞工具）与 `ToolContext` 的显式依赖注入。
7. [tool.rs](../crates/medal-core/src/tool.rs)  
   - **看点**：`TypedTool` 到 `dyn Tool` 的适配器模式（`TypedToolAdapter<T>` 在注册时一次性生成并缓存 JSON Schema），以及 `ToolRegistry` 的 `BTreeMap` 排序和 `scoped()` 子代理权限裁剪。
8. [state.rs](../crates/medal-core/src/state.rs)  
   - **看点**：纯函数事件溯源 DAG 的不变量校验、防环检测（`HashSet`）与 `fork_to()` 非破坏式分叉。
9. [context.rs](../crates/medal-core/src/context.rs)  
   - **看点**：`ContextProjector::project` 如何从最新 `CompactionCheckpoint` 向后投影，以及为何用 `compaction_threshold_percent: u8` 整数百分比替代浮点阈值。
10. [policy.rs](../crates/medal-core/src/policy.rs)  
    - **看点**：可组合 `Policy` Trait（`Abstain` / `HardDeny`）、`ProtectedPathPolicy`、`ShellPrefixPolicy`、分级 `PolicyMode` Bypass 归并顺序，以及零依赖线性时间 `glob_match` 算法。
11. [scheduler.rs](../crates/medal-core/src/scheduler.rs)  
    - **看点**：仅 60 行实现带因果写屏障的最大连续只读并行拆批算法。

### 第三站：M2 异步内核、存储与确定性回放测试（约 20 分钟读完）
12. [truncation.rs](../crates/medal-core/src/truncation.rs) & [compaction.rs](../crates/medal-core/src/compaction.rs)  
    - **看点**：安全多字节 UTF-8 字符边界头尾截断落盘保护，以及确定性无网摘要器 / 模型驱动摘要器。
13. [pipeline.rs](../crates/medal-core/src/pipeline.rs)  
    - **看点**：6 步统一工具拦截管线、`ApprovalBroker` 先注册 `oneshot` 再发事件的无竞态/无死锁设计，以及只读并发 `try_join_all` 下的异常级联取消。
14. [runtime.rs](../crates/medal-core/src/runtime.rs) & [subagent.rs](../crates/medal-core/src/subagent.rs)  
    - **看点**：顶层 `tokio::select!` 并发监听指令与 Turn 任务、`SessionJournal` 先持久化再更新内存 DAG 的单写者事务性、`ContextOverflow` 自动压缩重试，以及 `SubagentSpawner` 级联取消。
15. `crates/medal-store/src/`（[memory.rs](../crates/medal-store/src/memory.rs) & [jsonl.rs](../crates/medal-store/src/jsonl.rs)）  
    - **看点**：按会话粒度异步加锁、崩溃掉电尾部残缺行恢复与中间行损坏强报错。
16. 集成回放测试：[replay_tests.rs](../crates/medal-core/tests/replay_tests.rs) & [resume_integration.rs](../crates/medal-store/tests/resume_integration.rs)  
    - **看点**：如何用 `Barrier` 证明真并发、如何无网络验证审批/Bypass/取消/插话/溢出压缩/Hooks/子代理/跨进程断点恢复与分叉。

### 第四站：M3 / M3.5 多模型适配、双平台 OS 沙箱与 Coding 工具包（约 25 分钟读完）
17. `crates/medal-provider/src/`（[http.rs](../crates/medal-provider/src/http.rs)、[anthropic.rs](../crates/medal-provider/src/anthropic.rs)、[openai_responses.rs](../crates/medal-provider/src/openai_responses.rs)、[openai.rs](../crates/medal-provider/src/openai.rs)、[preset.rs](../crates/medal-provider/src/preset.rs)）  
    - **看点**：以 **3 条核心线协议 + 声明式方言 + 2026 模型预设** 架构覆盖全主流生态：
      - `AnthropicProvider`：默认升级 `2026-10-21` + Claude 5.6（`Bearer` 鉴权、`thinking: adaptive`、`output_config.effort`、禁传 `temperature`、`1h` Cache TTL、`refusal`/`pause_turn`/`model_context_window_exceeded` 溢出触发压缩重试），并保留 `2023-06-01` 与 DeepSeek Anthropic 兼容无签名思考块模式；
      - `OpenAiResponsesProvider`：面向 `gpt-6.3-astra` 的原生 `/v1/responses` 实现，支持 `store: false` + `reasoning.encrypted_content` 无损加密推理往返与 `prompt_cache_key`/`12h`；
      - `OpenAiProvider`：通过 `SystemRole`/`MaxTokensField`/`ChatReasoningStyle`/`ReasoningHistoryPolicy` 等方言枚举服务 DeepSeek V4.1 Flash（`deepseek-flash`，回传 `reasoning_content` 防 400）、OpenRouter、Ollama 与 vLLM；
      - `ModelPreset`：绑定 `claude-opus-5-6`、`claude-sonnet-5-6`、`gpt-6.3-astra`（自动在 240K 触发压缩避开 272K 翻倍阶梯价）、`deepseek-flash` 的预算与默认配置。
18. `crates/medal-sandbox/src/`（[path_guard.rs](../crates/medal-sandbox/src/path_guard.rs)、[process.rs](../crates/medal-sandbox/src/process.rs)、[seatbelt.rs](../crates/medal-sandbox/src/seatbelt.rs)、[bwrap.rs](../crates/medal-sandbox/src/bwrap.rs)）  
    - **看点**：规范化祖先回溯防软链接逃逸、并发排空管道防死锁 + 超时/取消强杀；在 `#![forbid(unsafe_code)]` 下分别实现 macOS 内建 Seatbelt SBPL（含 `.git` 只读 carve-out 与完整网络阻断）和 Linux Bubblewrap（支持 `MEDAL_BWRAP_PATH`、系统 `bwrap`、同级/托管静态 `medal-bwrap` 自动发现与 userns/AppArmor 健康探测，整根只读 + 工作区可写 + `.git` 只读叠加挂载 + `--unshare-net`/`--unshare-pid`/`--die-with-parent`）。
19. `crates/medal-tools/src/`（[lib.rs](../crates/medal-tools/src/lib.rs) 与 7 个工具模块 + [coding_tools_tests.rs](../crates/medal-tools/tests/coding_tools_tests.rs)）  
    - **看点**：零依赖 `medal-sandbox` 实现全部 7 个强类型工具（`read_file`/`write_file`/`edit_file`/`glob`/`grep`/`shell_exec`/`spawn_subagent`），返回 Unified Diff 并遵循 `.gitignore`。

---

## 五、本地生成中文 API 文档浏览器视图

你可以随时在项目根目录执行以下命令，用浏览器交互式浏览所有 Trait、类型与中文设计注释：

```bash
cargo doc --workspace --no-deps --open
```

---

## 六、里程碑进度与后续规划（M1 → M4）

- **M1（已完成）**：Workspace 骨架 + `medal-protocol` + `medal-core` Port Traits 与 Functional Core。
- **M2（已完成）**：可组合 `Policy` + `PolicyMode` 重构、`AgentRuntime` Actor、`ToolPipeline`（6 步管线）、`SubagentSpawner`、`medal-store`（JSONL 崩溃安全存储 + 内存存储）以及全套零网络确定性回放与恢复分叉测试。
- **M3 / M3.5（已完成）**：`medal-provider`（3 协议 + 方言开关 + 2026 模型预设：Anthropic `2026-10-21` / Claude 5.6、OpenAI Responses / `gpt-6.3-astra`、OpenAI Chat / `deepseek-flash`）、`medal-sandbox`（工作区防逃逸 + macOS Seatbelt & Linux Bubblewrap `.git` 只读保护 + `NoopSandbox`）、`medal-tools`（7 个强类型 Coding 工具与 `CodingToolpack`）。
- **M4（已完成：CLI/REPL 组合根与端到端闭环）**：
  - `medal-provider::catalog`：纯解析 `models.dev/api.json`、USD 成本估算器（`ModelPricing`）、协议方言推断与显式目录拉取；
  - `medal-cli`：四级优先级配置（CLI > 通过 `--trust-project-config` 启用的 `.medal.toml` > `~/.medal/config.toml` > `models.dev` 本地缓存/内置预设）、`models list/sync`、`sessions list/show`、流式终端渲染（含思考分节、审批提示与单轮费用统计）、Ctrl-C 取消当前 Turn 而不退出 REPL、斜杠命令以及全链路 E2E 集成测试。

## 在 Rust 客户端中使用 Medal

默认入口为 `medal_bootstrap::client::Client`，由 `medal_app::AppSession<NativeHost>` 提供。调用方将工作区和显式选项交给 `LaunchOptions`，通过 `resolve_config_with_auth` 合并受信的配置、模型目录与凭据。构造 `Launch` 时将同一组配置、目录和凭据传入装配选项，供恢复及选模复用。参见[独立客户端测试](../crates/medal-bootstrap/tests/native_client.rs)。

- 一个实例持有一个事件接收端。运行回合时持续消费事件并处理审批和提问，退出时调用 `shutdown`。切换到另一会话成功后代际号递增，界面应丢弃旧代际的异步结果。
- 文件恢复前向用户展示预览并取得确认。Actor 将恢复与新回合、写锁交接串行执行。联合回退先整批预检，再逐文件写入，复核成功后切换分支。中途出错时已经完成的写入保留。
- 持久会话在 `<session-id>.snapshots/restore-v1.json` 记录进度。重新打开会话只提示中断，客户端可通过 `changes` 查看进度，确认原选择后重试，或调用 `forget_restore` 清除进度并保留文件和对话。
- 只读当前策略时调用 `handle().policy_mode()`。要读取分支头、模型、供应商、思考配置、策略和待办时调用 `branch_state()`。两者都无需投影对话历史。查询上下文用量用 `status()`，同时需要回退点时用 `snapshot()`。
- 分叉或回退后，`medal-app` 根据当前分支规划策略和沙箱恢复，`medal-bootstrap` 更新适配器，不重复记录配置变更。模型无法初始化时，终端可安装占位适配器并提示登录或切换模型，原生客户端会关闭会话。若所需的运行时配置无法应用，两端都会停止会话。
- 终端和原生客户端通过 `SessionChange` 区分新建、切换和同 ID 重载。恢复会话时，应用层根据 `PreparedSwitch` 中的状态解析模型、策略与沙箱配置。装配层等待 Core 就绪后，客户端一起更新事件接收端和代际号。准备失败时，原会话和代际号保持不变。
- 同 ID 重载要求持久会话目录和工作区保持不变。空闲 Actor 用 `SessionRevision` 同时核对会话 ID、分支头和日志长度。即使回退到原分支头，日志长度也能识别这期间的变化。写锁交接成功会终止旧 Actor，此后若启动失败，需重新恢复磁盘会话。参见[跨客户端测试](../crates/medal-cli/tests/live_config_guardrails.rs)。
- 终端和原生客户端通过 `RuntimeChange` 隔离构建候选技能、适配器和系统提示词，由 `SessionHandle::apply_runtime_update_checked` 在单次空闲命令中整体提交。Core 内部按 `Prepare → Persist → Apply` 三阶段处理运行时配置更新与实时设置变更：先只读校验启动锁、委托审批兼容性、忙碌状态并规划审计记录与事件，再预留事件容量并写入日志，确认落盘后再不可失败地替换内存态；调用方已取消的排队控制请求会被直接跳过，任何前置失败均保持原有配置、技能、会话审批和提示词不变。
- 磁盘配置重载、项目信任校验、记忆/技能刷新、权限规则与会话级沙箱边界调整、以及 `auth.json` 凭据管理分别由 `medal-bootstrap::{reload, settings, accounts}` 统一提供，原生客户端通过 `Client::{reload_config, refresh_context, add_permission_rule, remove_permission_rule, update_sandbox_policy, save_provider_auth, remove_provider_auth}` 与 CLI 共用同一实现。
- 宿主可以分别实现 `ConfigurationHost` 和 `CredentialHost`。客户端可用 `configuration()` 与 `credentials()` 判断是否显示对应操作，已有的直接调用接口继续可用。运行 `cargo run --locked -p medal-bootstrap --example headless` 可验证[离线客户端](../crates/medal-bootstrap/examples/headless.rs)。
- 持久化运行时设置时，Core 先校验请求并预留事件容量，再在阻塞线程上执行宿主提供的 `RuntimeWrite`。宿主在锁内核对文件快照。写入失败时保留原运行时。审计追加失败时按相反顺序恢复文件，若其他写入者已修改文件则报告冲突。成功后发布运行时和事件，宿主收到确认后更新缓存。进程崩溃时不保证多个文件原子恢复。项目信任记录和默认模型仍在提交后尽力保存。
- 排队时取消会跳过写入，进入提交后由 Actor 完成操作。Actor 在发布版本和事件前让文件编辑的先读后写规则随新工具一起生效。需要写盘的设置请在回合间保存，临时调整权限模式或思考配置仍可在回合中生效并延迟记录审计。
- `AppSession::runtime_state()` 可直接读取最近一次提交的状态，不消费事件。需要等待之前已入队的命令时，使用 `handle().ordered_runtime_state().await`。异步构建候选配置前记录 `revision`，通过 `RuntimeChange::at_revision` 绑定。Core 在写盘前核对版本，确认中返回本次提交的准确版本。版本仅在当前 Actor 生命周期内有效。只改提示词或审批器也会推进版本，即使日志头没有移动。重新打开同一会话后旧版本失效。
- 若调用方丢失确认，CLI 和原生客户端在修改设置前从 Core 同步权限模式和思考配置。若丢失适配器或提示词变更的确认，继续使用缓存更新配置会被拒绝，需显式重载配置。原生客户端可调用 `client.reload_config(None)`。若 Provider 已更换，重载时使用当前凭据重新解析 Core 已提交的目标。缺少凭据时使用占位实现，`provider_ready()` 返回 `false`。仅刷新提示词时仍保留调用方注入的 Provider。
- Core 的 Actor 主循环负责消息与任务完成顺序，生命周期、实时设置、分支、标题分别处理。回合主循环保留工具执行、审计落盘和用户纠偏顺序，续写和恢复计数由 `TurnProgress` 管理。
