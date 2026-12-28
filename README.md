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
   - `medal-cli`（Layer 4）：组合根装配与流式 CLI/REPL。
2. **Event-Sourced DAG 与 Prompt-Cache 优化**
   - 只追加（Append-Only）JSONL 会话日志，原生支持崩溃恢复、任意节点无损分叉（`Fork`）、`CompactionCheckpoint` 投影与溢出错自动压缩重试。
3. **3 大 LLM 线协议 + 方言开关 + `models.dev` 目录**
   - `AnthropicProvider`（`2026-10-21` + Claude Opus/Sonnet 5.6 Adaptive Thinking & Effort + `1h` Cache TTL，兼顾 `2023-06-01` 与 DeepSeek Anthropic 兼容模式）；
   - `OpenAiResponsesProvider`（`/v1/responses`，面向 `gpt-6.3-astra`，支持无状态 `reasoning.encrypted_content` 往返与 240K 成本阶梯拐点主动压缩）；
   - `OpenAiProvider`（`/v1/chat/completions`，覆盖 `deepseek-flash` / V4.1 Flash `1214` 的 `reasoning_content` 历史回传、OpenRouter、Ollama、vLLM）；
   - 支持从 `https://models.dev/api.json` 同步模型限额、特性标识与 USD 单价到本地缓存。
4. **双平台 OS 沙箱 + 可组合策略链**
   - 工作区路径边界校验（防 `..` 与符号链接逃逸）+ macOS Seatbelt + Linux Bubblewrap（`bwrap`，支持 `.git` 只读 carve-out 与网络/PID 隔离），全工作空间 `#![forbid(unsafe_code)]`；
   - 可组合 `Policy` 策略链 + 分级 Bypass（`standard` / `auto-edit` / `bypass-approvals` / `dangerously-bypass-all`），`HardDeny` 硬红线永不可绕过，切换全部审计留痕。
5. **强类型工具体系与因果并发**
   - 基于 `TypedTool` + `schemars` 自动生成 JSON Schema；
   - 按连续只读并行、写操作串行屏障自动拆批执行（`read_file`、`write_file`、`edit_file`、`glob`、`grep`、`shell_exec`、`spawn_subagent`）。

---

## 快速上手

### 1. 构建并查看可用模型目录

```bash
cargo build --workspace
cargo run -p medal-cli -- models list
```

可选从 `models.dev` 同步最新社区模型目录与单价到本地缓存（`~/.medal/cache/models.dev.json`）：

```bash
cargo run -p medal-cli -- models sync
```

### 2. 配置密钥并运行 Coding Agent

默认启用 OS 沙箱。Linux 需要安装 Bubblewrap（`bwrap`），macOS 需要 `/usr/bin/sandbox-exec`。缺少后端时会话启动失败。仅在信任工作区并接受进程不受 OS 沙箱约束时使用 `--no-sandbox`。

各厂商的 API Key 只会自动用于对应的官方地址。自建网关可以在受信任配置中设置 `api_key_env`，指定使用哪个环境变量。指定后不会回退到其他密钥。未指定时，`MEDAL_API_KEY` 是通用备用密钥，请仅在目标地址可信时设置。

`medal run` 在鉴权失败、模型流提前结束、耗尽 `max_turn_steps` 或其他运行时错误时返回非零退出码。REPL 会报告本轮错误并继续等待输入。手动 `/compact` 支持 Ctrl-C 取消，空会话会提示无可压缩内容。

默认策略只对带有已知参数的 Git 查询和常用 Cargo 测试、检查命令免审批。含引号、变量、重定向或未知参数的命令会回到常规审批流程。Shell 的标准输出和标准错误各保留最多 1 MiB 原始数据，超限保留首尾并标注省略字节数。

```bash
# Anthropic Claude 5.6（默认模型 claude-sonnet-5-6）
export ANTHROPIC_API_KEY="sk-ant-..."
cargo run -p medal-cli -- --workspace /path/to/repo

# OpenAI GPT-6.3 Astra（Responses API）
export OPENAI_API_KEY="sk-..."
cargo run -p medal-cli -- --model gpt-6.3-astra --effort high run "Inspect Cargo.toml and summarize modules"

# DeepSeek V4.1 Flash 1214
export DEEPSEEK_API_KEY="sk-..."
cargo run -p medal-cli -- --model deepseek-flash run "Run cargo test and analyze failures"
```

#### OpenAI 兼容网关

可以直接传入网关根地址。Chat Completions 和 Responses 会自动补上 `/v1`，已填写的 `/v1`、自定义路径前缀和 DeepSeek 官方根路径保持不变。

```bash
medal --base-url http://127.0.0.1:3425 --model workbuddy-ai/deepseek-v4.1-flash models list
medal --base-url http://127.0.0.1:3425 --model workbuddy-ai/deepseek-v4.1-flash run "Summarize this project"
```

指定网关且模型未收录时，CLI 在会话启动前尝试查询一次同一网关的 `/models`，按完整模型 ID 匹配上下文长度、输出上限和价格。查询最多等待 3 秒，失败时使用本地默认值。结果只在当前进程生效，显式模型配置优先。目录价格按每百万 Token 显示，来自网关的每 Token 报价仅用于估算。

`max_output_tokens` 是模型能力上限。每次请求默认最多生成 16,384 Token，并受模型上限约束。需要更长回复时，在受信任配置中设置 `max_tokens`。

### 3. 会话恢复、分叉与控制命令

```bash
# 列举历史会话
cargo run -p medal-cli -- sessions list

# 查看某个会话的事件节点与 EntryId
cargo run -p medal-cli -- sessions show <SESSION_ID>

# 从断点恢复或从指定 EntryId 分叉
cargo run -p medal-cli -- --resume <SESSION_ID> --fork <ENTRY_ID>
```

恢复时默认使用会话创建时的模型，可通过 `--model` 切换。权限由本次启动的配置决定，历史 `/mode` 变更仅供审计。取消工具后，未完成的调用会记录为错误结果，重试前应检查已产生的副作用。

交互式 REPL 内支持的斜杠命令：`/help`、`/status`、`/mode <name>`、`/compact [focus]`、`/fork <entry_id>`、`/sessions`、`/exit`。

### 4. 可选配置文件（`~/.medal/config.toml` 或 `<workspace>/.medal.toml`）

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
