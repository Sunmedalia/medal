# medal

采用 **Rust Edition 2024** 构建的可扩展、生产级 **AI Agent Harness（智能体运行时内核 + Coding Agent CLI）**。

- 可视化架构图：[docs/architecture.excalidraw](docs/architecture.excalidraw)
- 中文架构研读指南：[docs/design.zh-CN.md](docs/design.zh-CN.md)
- 英文架构规格：[docs/design.md](docs/design.md)

---

## 核心特性

1. **严格无环分层与依赖倒置（Hexagonal / Port-Adapter）**
   - `medal-protocol`（Layer 0）：零异步运行时、零 I/O 的纯领域 IR 与事件溯源协议；
   - `medal-core`（Layer 1）：领域无关执行内核（`Functional Core, Imperative Shell`），以 6 大 Port Trait 屏蔽外设差异；
   - `medal-store` / `medal-provider` / `medal-sandbox` / `medal-tools`（Layer 2 & 3）：彼此零横向依赖，可独立单测与替换；
   - `medal-cli`（Layer 4）：组合根装配、项目记忆发现、可扩展斜杠命令注册表与流式 CLI/REPL。
2. **Event-Sourced DAG 与 Prompt-Cache 优化**
   - 只追加（Append-Only）JSONL 会话日志，原生支持崩溃恢复、任意节点无损分叉（`Fork` / `/rewind`）、`CompactionCheckpoint` 投影与溢出错自动压缩重试。
3. **3 大 LLM 线协议 + 方言开关 + `models.dev` 目录**
   - `AnthropicProvider`（`2026-10-21` + Claude Opus/Sonnet 5.6 Adaptive Thinking & Effort + `1h` Cache TTL，兼顾 `2023-06-01` 与 DeepSeek Anthropic 兼容模式）；
   - `OpenAiResponsesProvider`（`/v1/responses`，面向 `gpt-6.3-astra`，支持无状态 `reasoning.encrypted_content` 往返与 240K 成本阶梯拐点主动压缩）；
   - `OpenAiProvider`（`/v1/chat/completions`，覆盖 `deepseek-flash` / V4.1 Flash `1214` 的 `reasoning_content` 历史回传、OpenRouter、Ollama、vLLM）；
   - 支持从 `https://models.dev/api.json` 同步模型限额、特性标识与 USD 单价到本地缓存。
4. **双平台 OS 沙箱 + 可组合策略链**
   - 工作区路径边界校验（防 `..` 与符号链接逃逸）+ macOS Seatbelt + Linux Bubblewrap（`bwrap`，支持 `.git` 只读 carve-out 与网络/PID 隔离），全工作空间 `#![forbid(unsafe_code)]`；
   - 可组合 `Policy` 策略链 + 分级模式（`standard` / `plan` / `auto-edit` / `bypass-approvals` / `dangerously-bypass-all`），`HardDeny` 硬红线永不可绕过，切换全部审计留痕。
5. **强类型工具体系与因果并发**
   - 基于 `TypedTool` + `schemars` 自动生成 JSON Schema；
   - 按连续只读并行、写操作串行屏障自动拆批执行（`read_file`、`write_file`、`edit_file`、`glob`、`grep`、`shell_exec`、`spawn_subagent`）。

---

## 快速上手

### 1. 构建并查看可用模型目录

```bash
cargo build --workspace
cargo run -p medal-cli -- models list
cargo run -p medal-cli -- models show claude-sonnet-5-6
```

可选从 `models.dev` 同步最新社区模型目录与单价到本地缓存（`~/.medal/cache/models.dev.json`）：

```bash
cargo run -p medal-cli -- models sync
```

### 2. 配置密钥并运行 Coding Agent

默认启用 OS 沙箱。Linux 需要安装 Bubblewrap（`bwrap`），macOS 需要 `/usr/bin/sandbox-exec`。缺少后端时会话启动失败。仅在信任工作区并接受进程不受 OS 沙箱约束时使用 `--no-sandbox` 或 `--sandbox danger-full-access`。

各厂商的 API Key 只会自动用于对应的官方地址。自建网关可以在受信任配置中设置 `api_key_env`，指定使用哪个环境变量。指定后不会回退到其他密钥。未指定时，`MEDAL_API_KEY` 是通用备用密钥，请仅在目标地址可信时设置。

`medal run` / `medal exec` / `medal -p` 在鉴权失败、模型流提前结束、耗尽 `max_turn_steps` 或其他运行时错误时返回非零退出码。指定 `-o` 时，仅在本轮成功后写入最后一条回复，失败时保留已有文件。REPL 会报告本轮错误并继续等待输入。手动 `/compact` 支持 Ctrl-C 取消，空会话会提示无可压缩内容。

`--sandbox read-only` 将代理工具限制为读取文件和纯计算，即使同时指定 `--full-auto` 也会生效。会话中无法通过 `/mode` 或 `/plan off` 解除限制，本地 `!` 命令也会停用。

默认策略只对带有已知参数的 Git 查询和常用 Cargo 测试、检查命令免审批。含引号、变量、重定向或未知参数的命令会回到常规审批流程。Shell 的标准输出和标准错误各保留最多 1 MiB 原始数据，超限保留首尾并标注省略字节数。

```bash
# Anthropic Claude 5.6（默认模型 claude-sonnet-5-6）
export ANTHROPIC_API_KEY="sk-ant-..."
cargo run -p medal-cli -- -C /path/to/repo

# 带初始提示进入交互式 REPL，或配合 -p/--print 无头打印
medal "Inspect Cargo.toml and summarize modules"
echo "Summarize this diff" | medal -p --output-format stream-json

# OpenAI GPT-6.3 Astra（Codex 风格无头执行 + 结构化 JSON 输出 + 写最后回复到文件）
export OPENAI_API_KEY="sk-..."
cargo run -p medal-cli -- -m gpt-6.3-astra --effort high --full-auto exec -o summary.txt "Run tests"

# 只读代码审查（默认进入 PolicyMode::Plan）
medal review --uncommitted
medal review --base main

# 环境与沙箱诊断、配置检查
medal doctor
medal config show
```

#### OpenAI 兼容网关

可以直接传入网关根地址。Chat Completions 和 Responses 会自动补上 `/v1`，已填写的 `/v1`、自定义路径前缀和 DeepSeek 官方根路径保持不变。

```bash
medal --base-url http://127.0.0.1:3425 --model workbuddy-ai/deepseek-v4.1-flash models list
medal --base-url http://127.0.0.1:3425 --model workbuddy-ai/deepseek-v4.1-flash run "Summarize this project"
```

指定网关且模型未收录时，CLI 在会话启动前尝试查询一次同一网关的 `/models`，按完整模型 ID 匹配上下文长度、输出上限和价格。查询最多等待 3 秒，失败时使用本地默认值。结果只在当前进程生效，显式模型配置优先。目录价格按每百万 Token 显示，来自网关的每 Token 报价仅用于估算。

`max_output_tokens` 是模型能力上限。每次请求默认最多生成 16,384 Token，并受模型上限约束。需要更长回复时，在受信任配置中设置 `max_tokens`。

### 3. 会话恢复、分叉与管理

```bash
# 继续当前工作区最近一次会话（支持前缀匹配与 --last）
medal -c
medal resume --last
medal resume <SESSION_ID_OR_PREFIX>

# 查看、重命名、导出或删除持久化会话
medal sessions list --all
medal sessions show <SESSION_ID_OR_PREFIX>
medal sessions rename <SESSION_ID_OR_PREFIX> "refactor cli"
medal sessions export <SESSION_ID_OR_PREFIX> --output transcript.md
medal sessions delete <SESSION_ID_OR_PREFIX>

# 从指定 EntryId（或唯一前缀）分叉新分支
medal --resume <SESSION_ID_OR_PREFIX> --fork <ENTRY_ID_OR_PREFIX>
```

`/resume last` 选择当前工作区中最近的其他会话。`--ephemeral` 不保存会话日志，也不读写 REPL 历史文件，不能用于恢复磁盘会话。

恢复时默认使用会话最近使用的模型（含运行中 `/model` 切换记录），可通过 `-m/--model` 切换。默认沿用已保存的系统提示词。`--system-prompt` 可在本次运行中替换提示词，`--append-system-prompt` 可追加指令。`--no-memory` 会按本次配置重新生成提示词，排除历史记忆文件。权限由本次启动的配置决定，历史 `/mode` 变更仅供审计。取消工具后，未完成的调用会记录为错误结果，重试前应检查已产生的副作用。

### 4. 交互式斜杠命令、快捷键与扩展

交互式 REPL 支持 `Tab` 自动补全（命令名、参数与 `@path`）、弱化灰字内联参数提示、语法高亮与多行续行（行尾 `\` 或未闭合 ```` ``` ```` 代码块）：

- **输入快捷语法**：
  - `@<path>` / `@"path with spaces"`：经 `WorkspacePathGuard` 校验后安全附着工作区文件内容或目录清单（目录清单遵循 `.gitignore`，附件有大小限制）。管道输入和代码审查的 Git 差异中的 `@path` 按原文处理。
  - `!<command>`：在工作区本地直接执行 Shell 命令，零 Token 消耗、不污染对话上下文，支持 Ctrl-C 取消。
- **内建斜杠命令（25 个）**：
  - **会话与分支**：`/new`（`/clear`）、`/resume`（`/r`）、`/sessions`（`/history`）、`/fork`、`/rewind`（`/undo`）、`/rename`、`/export`
  - **模型与权限**：`/model`（`/m`）、`/effort`（`/thinking`）、`/mode`、`/plan [off | <task>]`、`/permissions`（`/perms`）
  - **上下文与账单**：`/compact [focus]`、`/context`（`/ctx`）、`/cost`（`/usage`）、`/status`。费用按当前模型单价估算，切换模型后可能与实际账单不同。
  - **研发工作流**：`/diff`、`/review`、`/init`、`/memory [list | reload]`
  - **诊断与通用**：`/tools`、`/config`、`/doctor`、`/help [cmd]`（`/?`）、`/exit`（`/quit`、`/q`）
- **项目指令自动发现（`--no-memory` 可关闭）**：
  - 自动按 `~/.medal/{MEDAL,AGENTS}.md` → Git 仓库根逐级向下至当前工作区的 `{MEDAL,AGENTS,AGENTS.override,CLAUDE}.md` 顺序发现并注入系统提示词（单文件 32 KiB、总量 64 KiB 上限）。
- **自定义 Markdown 斜杠命令**：
  - 扫描 `~/.medal/commands/**/*.md` 与 `<workspace>/.medal/commands/**/*.md`（子目录自动映射为 `/dir:name`，支持可选 Frontmatter 与 `$ARGUMENTS` / `$1`..`$9` / `${1:-default}` 模板展开）。每个命令文件最大 256 KiB。仅在传入 `--trust-project-config` 时，项目命令才能临时覆盖 `mode` / `model` 或自动附加模板中指定的文件。`--config` 只加载指定的配置文件。

### 5. 可选配置文件（`~/.medal/config.toml` 或 `<workspace>/.medal.toml`）

默认忽略工作区 `.medal.toml`。检查文件后可用 `medal --trust-project-config` 为本次运行启用项目配置。该文件能指定模型服务地址、凭据来源、审批规则和沙箱开关。也可以使用 `--config <path>` 单独加载指定配置文件。

优先级顺序：**CLI 参数 > 已信任的项目 `.medal.toml` > 全局 `~/.medal/config.toml` > `models.dev` 缓存 > 内置预设**。

```toml
model = "claude-sonnet-5-6"
policy_mode = "auto-edit"
effort = "medium"
cache_ttl = "extended"
sandbox = true

[models."my-local-qwen"]
protocol = "open_ai_chat"
base_url = "http://127.0.0.1:11434/v1"
context_window = 128000
max_output_tokens = 16384
supports_thinking = true
preserve_reasoning_content = true
```

---

## 质量门禁验证

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo test --workspace
```

## 许可证

本项目采用 [MIT 许可证](LICENSE)。
