<div align="center">

<img src="docs/assets/banner.svg" alt="medal — Rust AI Agent Harness & Inline-TUI Coding Agent" width="100%" />

<p>
  <strong>基于 Rust Edition 2024 构建的生产级 AI Agent Harness（智能体运行时内核 + Coding Agent CLI）</strong><br/>
  严格无环六边形架构 · 事件溯源 DAG 会话 · 三大 LLM 线协议 · OS 级安全沙箱 · 原生滚动 Inline-TUI
</p>

<p>
  <a href="https://github.com/Sunmedalia/medal/actions/workflows/ci.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/Sunmedalia/medal/ci.yml?branch=main&style=flat-square&logo=githubactions&logoColor=white&label=CI" alt="CI" />
  </a>
  <a href="https://github.com/Sunmedalia/medal/releases">
    <img src="https://img.shields.io/github/v/release/Sunmedalia/medal?style=flat-square&logo=rust&logoColor=white&color=F59E0B&label=Release" alt="Release" />
  </a>
  <a href="https://www.rust-lang.org">
    <img src="https://img.shields.io/badge/Rust-2024%20%7C%20MSRV%201.88-EA580C?style=flat-square&logo=rust&logoColor=white" alt="Rust 2024" />
  </a>
  <img src="https://img.shields.io/badge/unsafe__code-forbid-10B981?style=flat-square&logo=shield&logoColor=white" alt="unsafe forbid" />
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/License-MIT-38BDF8?style=flat-square" alt="License: MIT" />
  </a>
</p>

<p>
  <a href="#一键安装与构建">一键安装</a> ·
  <a href="#核心特性矩阵">核心特性</a> ·
  <a href="#架构全景">架构全景</a> ·
  <a href="#快速上手">快速上手</a> ·
  <a href="#富终端-inline-tui-与斜杠命令">Inline-TUI 与快捷键</a> ·
  <a href="#安全模型与配置参考">配置与安全</a> ·
  <a href="docs/design.zh-CN.md">架构研读指南</a>
</p>

</div>

---

```text
── ╲ ╱ medal v0.0.5 ──────────────────────────────────────────────────────────────
  ◉  claude-sonnet-5-6 · high             │ /model switch  · Shift+Tab mode
     medal (main) · standard              │ @file attach  · !cmd local shell
     sandbox on · 2 memory · 32 cmds      │ Ctrl+O inspect · /help shortcuts
──────────────────────────────────────────────────────────────────────────────────

──────────────────────────────────────────────────────────────────────────────────
❯ Ask anything…
──────────────────────────────────────────────────────────────────────────────────
  standard · ⎇ main               claude-sonnet-5-6 · ●●●○○ high · ███▎░░░░ 12%
```

---

## 一键安装与构建

### 预编译二进制一键安装（Linux x64 & macOS ARM64）

```bash
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | sh
```

脚本会自动识别系统架构、下载对应预编译二进制并校验 `SHA256SUMS.txt` 后原子安装至 `~/.local/bin/medal`：
- **Linux x64**：无需 `apt` / `sudo`，同步自动安装仓库托管的零依赖静态沙箱 `medal-bwrap`（至同目录 `~/.local/bin/medal-bwrap`）；可用 `--sandbox-only` 仅安装沙箱或 `--no-sandbox` 跳过。
- **macOS**：直接复用系统内建 Seatbelt（`/usr/bin/sandbox-exec`），**无需额外下载任何沙箱依赖**。

支持指定版本与自定义安装目录：

```bash
# 安装指定版本、自定义目录或仅补充安装 Linux 沙箱
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | MEDAL_VERSION=v0.0.5 sh
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | sh -s -- --dir /usr/local/bin
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | sh -s -- --sandbox-only
```

<details>
<summary>支持的目标平台矩阵（随 GitHub Release 自动发布）</summary>

| 平台 | 架构 | Target Triple | 发布产物 | 沙箱后端 |
| :--- | :--- | :--- | :--- | :--- |
| **macOS** | Apple Silicon (`arm64`) | `aarch64-apple-darwin` | `medal-<tag>-aarch64-apple-darwin` | 系统内建 Seatbelt（`/usr/bin/sandbox-exec`，免下载） |
| **Linux** | `x86_64` / `amd64` | `x86_64-unknown-linux-gnu` / `musl` | `medal-<tag>-x86_64-unknown-linux-gnu`<br/>`medal-bwrap-<tag>-x86_64-unknown-linux-musl`（附 `bubblewrap-0.11.0.tar.xz`） | 仓库托管静态 `medal-bwrap`（或系统 `bwrap`） |

所有发布产物均附带 `SHA256SUMS.txt`，可在下载目录执行 `sha256sum -c SHA256SUMS.txt`（macOS 使用 `shasum -a 256 -c SHA256SUMS.txt`）手工核验；许可说明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

</details>

### 通过 Cargo 安装 / 本地源码编译

```bash
# 从仓库直接安装 CLI（Linux 若无 apt/bwrap，可再执行一条命令安装托管静态沙箱）
cargo install --git https://github.com/Sunmedalia/medal medal-cli
medal sandbox install

# 或本地克隆编译完整工作空间
cargo build --workspace
cargo run -p medal-cli -- models list
cargo run -p medal-cli -- models show claude-sonnet-5-6
```

在 TUI 中输入 `/login custom`，或在未配置时按 Enter，选择 **Custom gateway**。输入 Base URL，按 Tab 粘贴 API Key，再按 Enter 保存。Medal 随即从该网关请求模型列表，选中模型后按 Enter 使用。默认协议为 OpenAI Chat。需要切换协议或手填模型 ID 时，用 Tab 移动焦点、左右键选择协议，最后按 Ctrl+S 保存。

打开登录面板时，若本地模型目录缺失、损坏或已超过 24 小时，Medal 会在后台从 [models.dev](https://models.dev/) 下载公开目录。API Key 只用于对应提供商，目录请求不携带密钥。模型的上下文长度、输出限制、能力和价格优先使用显式配置及网关返回值，缺失项由目录补齐。离线时仍可使用缓存和内置配置。

也可手动刷新 `~/.medal/cache/models.dev.json`：

```bash
cargo run -p medal-cli -- models sync
```

---

## 核心特性矩阵

| 维度 | 核心能力 | 关键实现 |
| :--- | :--- | :--- |
| **严格分层架构** | Hexagonal / Port-Adapter 零环依赖 | `Layer 0` 纯协议 → `Layer 1` 6 大 Port 内核 → `Layer 2/3` 适配器零横向耦合 → `Layer 3.5` Inline TUI → `Layer 4` CLI 组合根 |
| **记忆与容错** | Event-Sourced DAG 会话树 & 压缩投影 | 只追加 JSONL 日志，原生支持崩溃恢复、任意节点 `/fork` 与 `/rewind`、`CompactionCheckpoint` 与溢出自动重试 |
| **多协议引擎** | 3 大线协议 + 方言开关 + `models.dev` | `Anthropic`（Adaptive Thinking + `1h` Cache TTL）、`OpenAI Responses`（加密推理态 & 240K 拐点压缩）、`OpenAI Chat`（DeepSeek / OpenRouter / Ollama / vLLM） |
| **安全沙箱** | 双平台 OS 隔离 + 不可绕过红线 | macOS `Seatbelt` & Linux `bwrap`（`.git` 只读隔离）+ 路径防逃逸 + 分级 `Policy` 链 + 全工作空间 `forbid(unsafe_code)` |
| **并发工具链** | 强类型 Schema + 因果并发调度 | `TypedTool` + `schemars`；连续只读工具并发，写/Shell 操作串行屏障（`read`/`write`/`edit`/`glob`/`grep`/`shell`/`subagent`） |
| **富终端体验** | Inline 原生滚动 TUI + 经典 REPL | 流式 Markdown/Diff 刷入原生 Scrollback、柔和边框多行输入框/大段粘贴折叠、`/fullscreen` 原地展开与拖拽复制、`@path`/`!shell` 与 32 个内建斜杠命令 |

---

## 架构全景

```mermaid
flowchart TB
  CLI["Layer 4 · medal-cli (Composition Root, Config & Slash Commands)"]
  APP["Layer 3 · medal-app (Session, Model, Memory & Command Services)"]
  TUI["Layer 3.5 · medal-tui (Inline Viewport, Streaming Markdown/Diff & Overlays)"]
  STORE["Layer 2 · medal-store (JSONL / Memory DAG)"]
  PROV["Layer 2 · medal-provider (Anthropic / Responses / Chat)"]
  SBX["Layer 2 · medal-sandbox (Seatbelt / bwrap / Noop)"]
  TOOLS["Layer 3 · medal-tools (TypedTool Toolpack)"]
  CORE["Layer 1 · medal-core (Functional Core & 6 Port Traits)"]
  PROTO["Layer 0 · medal-protocol (Zero-Runtime IR & Control Protocol)"]

  CLI --> APP
  APP --> CORE
  APP --> PROTO
  CLI --> PROTO
  CLI --> TUI
  CLI --> STORE
  CLI --> PROV
  CLI --> SBX
  CLI --> TOOLS
  CLI --> CORE
  TUI --> CORE
  STORE --> CORE
  PROV --> CORE
  SBX --> CORE
  TOOLS --> CORE
  TUI --> PROTO
  STORE --> PROTO
  PROV --> PROTO
  TOOLS --> PROTO
  CORE --> PROTO
```

- [应用层职责、控制面确认机制与本地迭代清单](docs/architecture-roadmap.zh-CN.md)
- 可视化交互架构图：[docs/architecture.excalidraw](docs/architecture.excalidraw)
- 中文深度架构研读：[docs/design.zh-CN.md](docs/design.zh-CN.md)
- 英文架构规格文档：[docs/design.md](docs/design.md)

---

## 快速上手

### 运行 Coding Agent（交互式 TUI / 无头脚本）

```bash
# Anthropic Claude 5.6（默认模型 claude-sonnet-5-6）
export ANTHROPIC_API_KEY="sk-ant-..."
medal -C /path/to/repo

# 带初始提示启动，或配合 -p/--print 无头运行与流式 JSON 输出
medal "Inspect Cargo.toml and summarize modules"
echo "Summarize this diff" | medal -p --output-format stream-json

# OpenAI GPT-6.3 Astra（Codex 风格无头执行 + 结构化结果写文件）
export OPENAI_API_KEY="sk-..."
medal -m gpt-6.3-astra --effort high --full-auto exec -o summary.txt "Run tests"

# 只读代码审查（默认进入 PolicyMode::Plan）
medal review --uncommitted
medal review --base main

# 环境诊断、沙箱检查/安装与有效配置查看
medal doctor
medal sandbox status
medal sandbox install
medal config show
```

### OpenAI 兼容网关（本地推理 / 聚合代理）

可以直接传入网关根地址；Chat Completions 和 Responses 会自动补全 `/v1`，已包含的 `/v1`、自定义路径前缀以及 DeepSeek 官方根路径均会原样保留：

```bash
medal --base-url http://127.0.0.1:3425 --model workbuddy-ai/deepseek-v4.1-flash models list
medal --base-url http://127.0.0.1:3425 --model workbuddy-ai/deepseek-v4.1-flash run "Summarize this project"
```

### 会话恢复、分叉与管理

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

---

## 富终端 Inline TUI 与斜杠命令

在交互式 TTY 中默认启动 **Inline 原生滚动 TUI**（支持 `--no-tui` 回退到经典 `rustyline` REPL）：已完成消息、代码块与彩色 Diff 直接刷入终端原生 Scrollback 以便自由选中复制；底部自适应视口承载流式尾部、工具状态、审批卡片与多行输入框。

### 核心快捷键与输入语法

| 快捷键 / 语法 | 作用 |
| :--- | :--- |
| `Enter` / `Alt+Enter` | 空闲提交或执行命令；Turn 运行中 `Enter` 发送 **Steer** 即时纠偏，`Alt+Enter` 加入 **Follow-up** 队列 |
| `Shift+Enter` / `Ctrl+J` / 行尾 `\` | 多行换行输入；大段粘贴自动折叠为 `[Pasted #N · M lines]` 胶囊，提交时无损展开 |
| `PgUp` / `PgDn` | 在审批卡片（含编辑拒绝理由时）翻页查看完整 Shell 命令/权限、Diff 预览或工具参数 |
| `Shift+Tab` | 循环切换策略模式（`standard` → `auto-edit` → `plan`）；`--sandbox read-only` 下锁定只读 |
| `Ctrl+P` / `Ctrl+T` / `Alt+E` | 模糊切换模型 / 切换实时 Thinking 预览 / 在 `/fullscreen` 下用键盘展开或折叠可见条目 |
| `Ctrl+Shift+C` / `Alt+C` / 鼠标拖拽 | 在 `/fullscreen` 下复制选中文本（或最近回复）；支持双/三击选词选行与滚轮滚动 |
| `/fullscreen`（`/fs`） | 切换交互式全屏工作区（支持鼠标点击展开工具/思考/Diff 与选区复制，再输入 `/fs` 或通过 `/settings` 切回） |
| `Esc` / `Esc ×2` | 关闭浮窗或优雅取消运行中 Turn/压缩；空闲时双击 `Esc` 打开 DAG 回退（`/rewind`）选择器 |
| `Ctrl+R` / `Ctrl+L` / `Ctrl+C ×2` / `Ctrl+D` | 历史反向搜索 / 清屏重绘 / 双击退出 / 空输入退出 |
| `Tab` | 模糊补全 `/commands`（含别名）、命令参数与 `@path` 工作区文件（自动按 `@"path with spaces"` 加引号） |
| `@<path>` / `@"path with spaces"` | 经 `WorkspacePathGuard` 校验后附着工作区文件或目录清单（遵循 `.gitignore`，受大小限制） |
| `!<command>` | 挂起 TUI 并在工作区执行本地 Shell 命令，零 Token 消耗、不污染上下文 |

### 32 个内建斜杠命令 & 自定义命令

| 分类 | 命令 |
| :--- | :--- |
| **会话与分支** | `/new`（`/clear`）、`/resume`（`/r`）、`/sessions`（`/history`）、`/fork`、`/rewind`（`/undo`）、`/rename`、`/export` |
| **模型与权限** | `/model`（`/m`）、`/models`、`/login`、`/logout`、`/effort`（`/thinking`）、`/mode`、`/plan [off \| <task>]`、`/permissions`（`/perms`） |
| **上下文与账单** | `/compact [focus]`、`/context`（`/ctx`）、`/cost`（`/usage`）、`/status`、`/todos` |
| **研发工作流** | `/diff`、`/review`、`/init`、`/memory [list \| reload]` |
| **界面与诊断** | `/tools`、`/settings`、`/fullscreen`（`/fs`）、`/statusbar`、`/config`、`/doctor`、`/help [cmd]`（`/?`）、`/exit`（`/quit`、`/q`） |

---

## 安全模型与配置参考

> [!IMPORTANT]
> **默认启用 OS 级安全沙箱**：
> - **macOS**：直接使用系统内建的 `/usr/bin/sandbox-exec`（Seatbelt），无需额外下载安装。
> - **Linux**：使用 Bubblewrap（`bwrap` / 仓库托管静态 `medal-bwrap`）。`install.sh` 会在 Linux x64 自动安装 `medal-bwrap`；通过 `cargo install` 安装或缺少系统 `bwrap` 且无法使用 `apt` 时，可执行 `medal sandbox install`（或在 TUI `/doctor` 一键安装）将静态 `medal-bwrap` 落盘至 `~/.medal/bin/medal-bwrap`。
> - **探测优先级与 Ubuntu 24.04+ AppArmor 兼容**：按 `MEDAL_BWRAP_PATH` → 系统 `/usr/bin/bwrap` / `/bin/bwrap` → `PATH` 中的 `bwrap` → 与 `medal` 同目录的 `medal-bwrap` → `~/.medal/bin/medal-bwrap` → `PATH` 中的 `medal-bwrap` 顺序解析；优先选用系统 `/usr/bin/bwrap` 以兼容默认开启 `apparmor_restrict_unprivileged_userns=1` 的 Ubuntu 24.04+。若仍缺少可用的 OS 沙箱后端，会话将拒绝启动；仅当你完全信任工作区且明确接受不受 OS 约束时，才应显式使用 `--no-sandbox` 或 `--sandbox danger-full-access`。

> [!NOTE]
> **凭据隔离与只读保护**：各厂商 API Key 只会自动发送至对应官方端点；自建网关需在受信任配置中显式指定 `api_key_env`，且指定后不会回退到其他密钥（`MEDAL_API_KEY` 仅作未指定时的通用备用密钥，请仅用于可信端点）。指定 `--sandbox read-only` 后即使同时传入 `--full-auto` 也会严格锁定为只读，且会话中无法通过 `/mode`、`/plan off` 或 `!` 本地命令解除。

<details>
<summary>运行时行为细节：网关发现、退出码、审批白名单、记忆文件与自定义命令规则</summary>

1. **退出码与 `-o` 输出**：`medal run` / `medal exec` / `medal -p` 在鉴权失败、模型流提前结束、耗尽 `max_turn_steps` 或运行时错误时返回非零退出码；指定 `-o` 时仅在本轮成功后写入最后一条回复，失败时保留原文件。手动 `/compact` 支持 `Ctrl-C` 取消。
2. **默认免审批与 Shell 输出上限**：默认策略仅对只读 Git 查询和常见参数白名单内的 Cargo 测试/检查命令免审批，含引号、变量、重定向或未知参数一律走常规审批流程。Shell `stdout`/`stderr` 各保留最多 1 MiB 原始输出，超限保留首尾并标注省略字节数。
3. **网关 `/models` 发现与输出上限**：使用 `--base-url` 且模型未收录于本地目录时，启动前会向同一网关的 `/models` 发起最多 3 秒的一次性元数据查询以获取上下文长度、输出上限与参考单价（网关报价仅作费用估算）。每次请求默认最多生成 `16,384` Token（受模型 `max_output_tokens` 约束），可通过受信任配置中的 `max_tokens` 调整。
4. **会话恢复与 `--ephemeral`**：`/resume last` 选择当前工作区中最近的其他会话；`--ephemeral` 不写会话日志也不读写历史文件，不可用于恢复。恢复默认沿用最近模型与已保存系统提示词；可通过 `--system-prompt` / `--append-system-prompt` / `--no-memory` 在本次运行覆盖。权限由本次启动配置决定，工具被取消后会记录为错误结果。
5. **项目记忆与自定义命令**：按 `~/.medal/{MEDAL,AGENTS}.md` → Git 仓库根逐级向下至工作区的 `{MEDAL,AGENTS,AGENTS.override,CLAUDE}.md` 自动发现注入（单文件 32 KiB、总量 64 KiB 上限，`--no-memory` 可关闭）。扫描 `~/.medal/commands/**/*.md` 与 `<workspace>/.medal/commands/**/*.md` 映射为 `/dir:name` 自定义命令（单文件最大 256 KiB，支持 `$ARGUMENTS` / `$1`..`$9` / `${1:-default}`）。管道输入和 `review` 的 git diff 中的 `@path` 按原文保留，不做附件展开。

</details>

### 配置文件（`~/.medal/config.toml` 或 `<workspace>/.medal.toml`）

默认忽略工作区 `.medal.toml`；在确认内容可信后，通过 `medal --trust-project-config` 在本次运行启用项目配置与项目级自定义命令覆盖能力（`--config <path>` 仅加载显式指定的配置文件）。

在 TUI 中使用 `/settings` 修改设置时，默认写入 `~/.medal/config.toml`。若启动时指定了 `--config <path>`，设置和自定义模型只写入该文件。通过 `--full-auto`、`--sandbox` 或 `--no-sandbox` 指定的沙箱状态在本次会话中锁定。

`/login` 将密钥保存到 `~/.medal/auth.json`，需要将 `HOME` 设为绝对路径。更换网关地址时请重新输入密钥，或先通过 `/logout <provider>` 移除旧凭据。若凭据文件损坏，先用 `/doctor` 备份并修复。

配置优先级：**CLI 参数 > 已信任项目 `.medal.toml` > 全局 `~/.medal/config.toml` > `models.dev` 缓存 > 内置预设**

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

## 开发与质量门禁

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked
```

## 许可证

本项目采用 [MIT 许可证](LICENSE)。
