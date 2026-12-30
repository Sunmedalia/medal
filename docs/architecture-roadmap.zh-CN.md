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

1. CLI 从配置构造候选 Provider、沙箱、工具注册表、压缩器和策略。应用层将它们与运行时配置组合，选择提交方式。
2. 显式选模通过 `reconfigure_with_events` 返回专属确认和需要显示的事件。同步修改模式和思考深度通过 `apply_setting` 取得本次确认。这些调用不再从公共事件流取走其他消息。
3. 普通热重载通过 `reconfigure` 向公共事件流发布通知。Actor 在写入前一次性预留所需容量，容量不足时返回错误，消费积压后可重试。异步设置命令仍由公共事件流通知 TUI。
4. 模型或提供商与策略模式同时变化时，单条 `ModelAndPolicyChanged` 记录承载两项变更。单项变更继续使用原有格式。CLI 在收到成功确认后发布配置和读后编辑规则。
5. 分叉回退采用 Actor 基于启动锁和恢复选项计算的快照。重装适配器时禁止追加审计节点。回合中修改模式和思考深度的确认表示运行时已接受，日志仍延迟到工具结果之后写入。

**兼容性**：新版本能读原有日志。旧版本无法识别含 `model_and_policy_changed` 的 JSONL，降级前保留备份。跨版本导出和恢复需要覆盖这类会话。

## 迭代清单

### 第一阶段 · 继续按职责拆分

- [x] 按账号、模型目录、生命周期、重配置、重载和设置拆分控制器，抽出凭据选择、模型发现版本管理和项目授权规则。
- [x] 拆出配置键、文件读写与测试，恢复参数移至应用层，配置优先级和显式 CLI 锁留在 CLI。
- [x] 提取历史会话、导出、Git 审查和自定义命令工作流，供不同交互入口复用。
- [ ] 将 `commands/builtin.rs` 按会话、诊断、配置、导出拆分。将回退、重命名、清除审批等仍按事件类型等待确认的路径改为专属应答，验证积压、取消及关闭场景。
- [ ] 将 `transcript.rs` 的工具展示、上下文报告与呈现模型拆开。将 `fullscreen.rs` 的布局、选择和滚动分别测试。保留窄屏、宽字符、流式更新和展开视图回归用例。
- [ ] 为 Cargo 工作区依赖关系增加 CI 检查。Core 仅依赖工作区内的 Protocol，App 和 TUI 不依赖具体适配器，CLI 保持组合根角色。

### 第二阶段 · 先建立基准，再优化长会话

- [ ] 构造 100、1,000、10,000 条记录的普通、分叉和已压缩会话。测量快照、投影、恢复、终端首帧和追加写入的 P50/P95 延迟及峰值内存，记录硬件与构建模式。
- [ ] 分离状态栏摘要和完整检查。状态栏复用上下文统计，按需加载回退点与工具定义。以全量投影为对照，验证换模、切分支、压缩、工具定义和系统提示变化后的结果。
- [ ] 评估按条目缓存 Token 估算及增量维护活跃路径的收益。缓存项必须区分估算器、模型和投影配置，避免跨分支复用错误结果。
- [ ] 记录公共事件队列积压和取消响应延迟。评估流式增量合并、状态订阅与取消独立通路，保留审批和生命周期事件的顺序及完整性。

### 第三阶段 · 存储与扩展

- [ ] 将媒体解码与 Blob 文件操作移出异步执行线程。测量大附件的保存耗时及对其他会话的影响。
- [ ] 评估合并更新可重建索引。保留 JSONL 主日志的持久化保证，覆盖进程退出、跨进程追加、索引过期、文件修复和分叉回退。
- [ ] 跨会话检索需求明确后再评估 SQLite 辅助索引。以冷启动、检索、写入和重建成本作为选型依据。
- [ ] 第二个客户端接入时，先用最小 ACP 或服务端适配器验证应用层复用，覆盖会话恢复、审批、取消和流式输出。

## 当前约束

工具选择和并发调用意图由模型判断。本轮不调整工具并发，不新增调度限额，保留已有读写顺序、审批、取消与沙箱行为。

## 维护时如何验证

| 场景 | 自动化检查 |
| --- | --- |
| 队列只剩一个空位，变更需要两条通知 | [Core 运行时测试](../crates/medal-core/src/runtime/tests.rs) 中的 `reconfiguration_is_atomic_and_does_not_wait_for_event_capacity` 验证普通提交失败时保留原状态，专属应答仍可成功 |
| 同名模型换提供商并切换权限 | [JSONL 测试](../crates/medal-store/src/jsonl.rs) 中的 `combined_change_matches_incremental_index_and_replay` 比较增量索引和完整回放 |
| 热重载被拒绝、旧确认滞留、历史会话缺少提供商 | [CLI 集成测试](../crates/medal-cli/tests/live_config_guardrails.rs) 验证运行时、配置、文件编辑规则和价格同步 |

```sh
cargo test --locked -p medal-app
cargo test --locked -p medal-core reconfiguration_is_atomic
cargo test --locked -p medal-store combined_change_matches
cargo test --locked -p medal-cli --test live_config_guardrails
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```
