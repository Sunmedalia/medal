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

### 3. 会话恢复、分叉与控制命令

```bash
# 列举历史会话
cargo run -p medal-cli -- sessions list

# 查看某个会话的事件节点与 EntryId
cargo run -p medal-cli -- sessions show <SESSION_ID>

# 从断点恢复或从指定 EntryId 分叉
cargo run -p medal-cli -- --resume <SESSION_ID> --fork <ENTRY_ID>
```

交互式 REPL 内支持的斜杠命令：`/help`、`/status`、`/mode <name>`、`/compact [focus]`、`/fork <entry_id>`、`/sessions`、`/exit`。

### 4. 可选配置文件（`~/.medal/config.toml` 或 `<workspace>/.medal.toml`）

优先级顺序：**CLI 参数 > 项目 `.medal.toml` > 全局 `~/.medal/config.toml` > `models.dev` 缓存 > 内置预设**。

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
