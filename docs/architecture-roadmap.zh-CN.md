# Medal 架构与后续迭代

基线为 PR #17（`4a97bf7`）。此次拆分保留会话恢复、任务收口、推理护栏和终端展开视图。以下按功能划分职责，后续每次迁移应能独立测试、独立回退。

## 已落地的边界

| 模块 | 负责 | 不应引入 |
| --- | --- | --- |
| [medal-app](../crates/medal-app/src/lib.rs) | 会话与命令服务、模型和凭据选择、运行时控制 | 终端组件、具体 Provider、CLI 参数 |
| [medal-core](../crates/medal-core/src/runtime/actor/reconfigure.rs) | 校验运行时状态、提交日志、替换依赖、返回变更结果 | CLI 参数、终端渲染 |
| [medal-cli](../crates/medal-cli/src/controller.rs) | 解析输入、装配适配器、协调前端和会话生命周期 | 重复实现运行时提交和历史回放规则 |
| [medal-tui](../crates/medal-tui/src/transcript/hydrate.rs) | 输入、布局、展示状态、历史视图恢复 | Provider 实现、凭据写入、会话策略决策 |
| [medal-protocol](../crates/medal-protocol/src/model.rs) | 消息、审计记录、模型协议和价格等共享类型 | 网络客户端和存储实现 |

### 业务规则放在哪里

下表中的模块位于 [medal-app/src](../crates/medal-app/src)。[CLI 控制器](../crates/medal-cli/src/controller) 负责连接服务与外部适配器。应用层和 TUI 各自只依赖工作区内的 core 和 protocol，可分别测试。

| 用例 | 应用层职责 | CLI 保留职责 |
| --- | --- | --- |
| 恢复、回退与历史管理 | `resume`、`history`、`sessions` 处理恢复选项、历史定位、删除保护、重命名与导出 | 打开存储、切换活跃会话、选择输出路径 |
| 账号与模型 | `auth`、`credentials`、`models`、`discovery` 管理凭据来源、端点隔离、模型候选与过期结果判定 | 装配 Provider、发起目录查询、调度后台任务 |
| 项目与命令 | `trust`、`permissions`、`sandbox` 处理信任和权限规则，`custom`、`prompt`、`memory`、`review` 处理模板、记忆与审查 | 解析命令、提供 Shell 执行入口、请求交互确认、分发结果 |
| 实时设置 | `settings`、`reconfigure` 编排设置变更和运行时确认 | 读取和编辑 TOML、解析配置优先级、构造运行时依赖 |

部分迁出的 Rust 辅助函数现在返回 `AppError`。CLI 边界通过 `From` 转换为 `CliError`。直接匹配旧错误类型的调用方需要调整。

### 控制流程

1. 客户端通过 `RuntimeChange` 在隔离状态中构造候选 Provider、沙箱、技能快照、工具注册表、压缩器、策略和系统提示词。应用层 `RuntimeServices::apply_with_prompt` 将它们与运行时配置组合，并经 `SessionHandle::apply_runtime_update` 单次提交给空闲 Actor。
2. 显式选模通过 `ReconfigureEvents::Inline`（兼容入口 `reconfigure_with_events`）返回专属确认和需要显示的事件。同步修改模式和思考深度通过 `apply_setting` 取得本次确认。这些调用不再从公共事件流取走其他消息。
3. 普通热重载通过 `ReconfigureEvents::Stream`（兼容入口 `reconfigure`）向公共事件流发布通知。Actor 在写入审计记录前统一校验启动锁、审批器兼容性和忙碌状态，并一次性预留所需事件容量；容量不足或日志写入失败时返回错误且不改变活跃状态。调用方已取消的排队变更会被直接跳过。异步设置命令仍由公共事件流通知 TUI。
4. 模型或提供商与策略模式同时变化时，单条 `ModelAndPolicyChanged` 记录承载两项变更。单项变更继续使用原有格式。沙箱或记忆/技能变化引起的系统提示词更新随同一次提交生效；客户端仅在收到 Core 成功确认后发布新配置、技能快照和读后编辑规则。
5. 分叉回退采用 Actor 基于启动锁和恢复选项计算的快照。重装适配器时禁止追加审计节点。回合中修改模式和思考深度的确认表示运行时已接受，日志仍延迟到工具结果之后写入。

**兼容性**：新版本能读原有日志。旧版本无法识别含 `model_and_policy_changed` 的 JSONL，降级前保留备份。跨版本导出和恢复需要覆盖这类会话。

## 迭代清单

### 第一阶段 · 按职责拆分（已完成）

- [x] 按账号、模型目录、生命周期、重配置、重载和设置拆分控制器，抽出凭据选择、模型发现版本管理和项目授权规则。
- [x] 拆出配置键、文件读写与测试，恢复参数移至应用层，配置优先级和显式 CLI 锁留在 CLI。
- [x] 提取历史会话、导出、Git 审查和自定义命令工作流，供不同交互入口复用。
- [x] 将 [内建命令](../crates/medal-cli/src/commands/builtin) 拆为目录、会话、诊断、设置、导出和工作区操作。分发层保留帮助和命令路由。
- [x] [Transcript](../crates/medal-tui/src/transcript) 分离呈现模型、工具展示、上下文报告与历史恢复。[全屏工作区](../crates/medal-tui/src/fullscreen) 分离布局、选择和滚动，覆盖窄屏、宽字符、流式更新和渐进展开。
- [x] CI 使用 [Cargo 依赖检查](../scripts/check-workspace-deps.py) 校验工作区内的直接依赖。Protocol 不引用其他成员，Core 只引用 Protocol，应用层、TUI 和具体适配器只引用 Core 与 Protocol，CLI 负责组合。检查涵盖开发、构建、可选和平台相关依赖。

#### 控制指令的确认语义

[SessionHandle](../crates/medal-core/src/runtime/handle.rs) 的同步等待路径通过每次调用独立的 oneshot 通道返回结果。CLI 的 `CommandExecContext` 已移除 `events` 字段，原 `drain_local_ack` 和 `drain_control_ack` 辅助函数也已移除。TUI 直接发起的异步指令仍可使用公共事件流，保留压缩期间的输入和取消处理。

| 操作 | 等待结果 |
| --- | --- |
| 启动分叉、`/fork`、`/rewind` | `fork_confirmed` 返回已落盘的分支头，成功后更新 CLI 和文件读取状态 |
| 重命名 | `rename_confirmed` 返回已落盘标题。回合中返回 `None` 表示排队，回合结束时写入最后一次请求的标题并发出事件 |
| 清除审批 | `clear_approvals_confirmed` 返回本次清除数量 |
| 手动压缩 | `compact_confirmed` 返回本次检查点事件或错误。取消返回 `CoreError::Cancelled`，运行时关闭会释放等待方 |

[运行时测试](../crates/medal-core/src/runtime/tests.rs) 覆盖公共队列已满、旧事件保留、回合中延迟落盘、压缩成功与取消、忙碌拒绝和关闭时的等待方。专属应答不会额外向公共队列写入同一条确认。

### 第二阶段 · 长会话性能（已完成）

基于 PR #18 合并后的 `5297f93`。详见[长会话基准、复现步骤与取舍](long-session-performance.zh-CN.md)。

- [x] 以 100、1,000、10,000 条记录的普通、分叉和已压缩会话，测量快照、状态、投影、恢复、首帧和追加写入的 P50/P95 及各场景进程峰值内存。
- [x] 状态栏与完整检查分离。状态栏复用单个会话的最新统计，回退点和工具目录按需读取。换模、切分支、压缩、工具定义、动态估算器及系统提示变化均有回归测试。
- [x] 增量维护活跃路径，优化 ASCII 估算与无需换行的短文本。已评估逐条 Token 缓存，本阶段仅缓存完整状态摘要。
- [x] 记录公共事件队列积压、取消分发与完成延迟。TUI 合并同轮相邻文本，保留审批和生命周期边界。继续使用按需状态查询与有序控制队列。

### 第三阶段 · 存储与扩展（存储优化与离线验证已完成）

基于 PR #19 合并后的 `492707c`。详见[存储基准、恢复规则和扩展条件](storage-performance.zh-CN.md)。

- [x] 将大附件解码、Blob 存取与 Provider 请求体序列化移至阻塞线程池，测量保存耗时和其他会话的响应时间。
- [x] 合并写入可重建索引，保留 JSONL 逐条同步。测试覆盖进程退出、跨进程追加、索引过期、文件修复和分叉回退。
- [x] 离线对比 JSON 和 SQLite 的摘要打开、检索、更新和重建成本。跨会话检索范围明确后再决定是否引入 SQLite。
- [x] 用无终端的进程内客户端验证会话恢复、审批、取消和流式输出。实际接入第二客户端时再选 ACP 或服务端协议。

## 当前约束

工具选择和并发调用意图由模型判断。本轮不调整工具并发，不新增调度限额，保留已有读写顺序、审批、取消与沙箱行为。

## 维护时如何验证

| 场景 | 自动化检查 |
| --- | --- |
| 队列只剩一个空位，变更需要两条通知 | [Core 运行时测试](../crates/medal-core/src/runtime/tests.rs) 中的 `reconfiguration_is_atomic_and_does_not_wait_for_event_capacity` 验证普通提交失败时保留原状态，专属应答仍可成功 |
| 启动锁拒绝、日志追加失败、提示词与模型同批提交 | [Core 运行时测试](../crates/medal-core/src/runtime/tests.rs) 中的 `runtime_update_preserves_launch_locks_and_commits_prompt_with_model` 与 `runtime_update_preserves_state_and_prompt_when_journal_append_fails` 验证失败不污染状态与日志 |
| 提交前后取消、审计失败后重试 | [Core 运行时测试](../crates/medal-core/src/runtime/tests.rs) 验证取消和事件顺序，[回放测试](../crates/medal-core/tests/replay/policy.rs) 验证逆序回滚和重试后只追加一次 |
| 配置写入失败、并发替换凭据 | [CLI 回归测试](../crates/medal-cli/tests/live_config_guardrails.rs) 与[原生客户端测试](../crates/medal-bootstrap/tests/native_client.rs) 核对文件内容、控制器和运行时 |
| 同名模型换提供商并切换权限 | [JSONL 测试](../crates/medal-store/src/jsonl.rs) 中的 `combined_change_matches_incremental_index_and_replay` 比较增量索引和完整回放 |
| 热重载被拒绝、排队取消、记忆刷新重试、历史会话缺少提供商 | [CLI 集成测试](../crates/medal-cli/tests/live_config_guardrails.rs) 与 [原生客户端测试](../crates/medal-bootstrap/tests/native_client.rs) 验证运行时、配置、技能快照、系统提示词、文件编辑规则和价格同步 |

```sh
python3 scripts/check-workspace-deps.py
cargo test --locked -p medal-core confirmed_
cargo test --locked -p medal-tui
cargo test --locked -p medal-app
cargo test --locked -p medal-core reconfiguration_is_atomic
cargo test --locked -p medal-store combined_change_matches
cargo test --locked -p medal-store --test storage_batch
cargo test --locked -p medal-cli --test cli_e2e headless_client
cargo test --locked -p medal-cli --test live_config_guardrails
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```
