<div align="center">

<img src="docs/assets/icon.png" alt="medal icon" width="128" height="128" />

<h1>medal</h1>

<p>
  <strong>基于 Rust Edition 2024 构建的生产级 AI Agent Harness（智能体运行时内核 + Coding Agent CLI）</strong><br/>
  严格无环六边形架构 · 事件溯源 DAG 会话 · 三大 LLM 线协议 · 跨生态 Agent Skills · OS 级安全沙箱 · Inline/Fullscreen TUI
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
    <img src="https://img.shields.io/badge/License-MIT-38BDF8?style=flat-square&logo=open-source-initiative&logoColor=white" alt="License: MIT" />
  </a>
</p>

<p>
  <a href="#快速开始">快速开始</a> ·
  <a href="#核心亮点">核心亮点</a> ·
  <a href="#架构概览">架构概览</a> ·
  <a href="#文档导航">文档导航</a> ·
  <a href="docs/design.zh-CN.md">架构研读</a>
</p>

</div>

---

```text
╭────────────────────────────────────────────────────────╮
│  ▀█▄ ▄█▀  medal v0.0.9                                 │
│   ▀███▀                                                │
│  ███❯███  model       claude-sonnet-5-6 high  /model   │
│   ▀███▀   directory   /path/to/medal                   │
│           skills      4 skills  /skills                │
╰────────────────────────────────────────────────────────╯

──────────────────────────────────────────────────────────────────────────────────
❯ Ask anything…
──────────────────────────────────────────────────────────────────────────────────
  standard · claude-sonnet-5-6 high · ⎇ main · ███▎░░░░ 12%
```

---

## 快速开始

### 一键安装（macOS Apple Silicon & Linux x86_64 / ARM64）

```bash
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | sh
```

- **macOS**：直接复用系统内建 Seatbelt（`/usr/bin/sandbox-exec`），零额外依赖。
- **Linux**：自动安装零依赖静态沙箱 `medal-bwrap`（无需 `apt` / `sudo`），并校验 `SHA256SUMS.txt`。
- 更多安装选项（指定版本、Cargo 安装、源码编译、平台产物矩阵）见 **[安装与构建指南](docs/installation.zh-CN.md)**。

### 启动使用

```bash
# 1. 交互式启动（未配置密钥时按 Enter 或输入 /login 即可在界面内配置厂商/自定义网关）
medal -C /path/to/repo

# 2. 或通过环境变量直连官方模型
export ANTHROPIC_API_KEY="sk-ant-..."
medal "Inspect Cargo.toml and summarize modules"

# 3. 无头脚本执行 / 代码审查 / Agent Skills / 环境诊断
echo "Summarize this diff" | medal -p --output-format stream-json
medal review --uncommitted
medal skills list
medal doctor
```

---

## 核心亮点

- **跨生态 Agent Skills（`SKILL.md`）**：按确定性优先级自动发现用户级 `~/.{agents,claude,medal}/skills` 与项目级 `.{agents,claude,medal}/skills`；系统提示词仅注入精炼 `<available_skills>` 目录（16 KiB 预算，项目级优先、保持 Prompt Cache 稳定），模型通过只读并发 `load_skill` 按需加载完整指令与附带资源，支持 `/<skill-name>`、`/skill:<name>`、`/skills [list | show | reload]` 热重载及 `--trust-project-config` 安全边界。
- **交互式终端 TUI**：默认 Inline 原生滚动视口（自由选中复制，支持 `/fullscreen` 全屏工作区与原地展开）、紧凑圆角欢迎卡片、重构对话流与清晰审批/Diff 预览、Truecolor 亮暗自适应主题（`/settings` 实时切换）、多行输入区、左对齐自适应状态栏、`@path` 附件、`!shell` 本地逃逸与 40 个内建斜杠命令。
- **会话变更与文件回退**：用 `/changes` 预览本分支内置工具写入的文件，按文件或轮次恢复。双击 `Esc` 后按 `Tab` 可选择同时回退对话，遇到外部修改会提示冲突。
- **事件溯源 DAG 会话**：只追加 JSONL 存储，原生支持崩溃恢复、任意节点 `/fork` 与 `/rewind`、上下文压缩投影与溢出自动重试。
- **三大 LLM 线协议与开放目录**：支持 Anthropic（Adaptive Thinking + `1h` Cache TTL）、OpenAI Responses（加密推理态）与 OpenAI Chat（DeepSeek / OpenRouter / Ollama / vLLM 等自定义网关），自动同步 `models.dev` 元数据。
- **OS 级沙箱与不可绕过安全红线**：macOS `Seatbelt` + Linux `bwrap` / `Landlock`（`.git` 只读隔离、凭据目录拒读、细粒度 `[sandbox_policy]` 与会话内 `/sandbox` 实时调整）+ 单次命令受控提权（`bypass_sandbox` 强制 `[OUTSIDE SANDBOX]` 逐次审批并保留核心 LLM 密钥脱敏）+ 沙箱拦截诊断提示 + 全工作空间 `forbid(unsafe_code)`。
- **强类型并发工具链**：`TypedTool` + `schemars` 自动生成 Schema；只读工具并发（含 `load_skill`）、写/Shell 操作串行屏障，支持后台 Shell 与子代理。

---

## 架构概览

`medal` 采用严格无环的六边形分层架构（`Layer 0 → Layer 5`），适配器之间零横向耦合，由 `scripts/check-workspace-deps.py` 门禁持续守卫：

```mermaid
flowchart TB
  CLI["Layer 5 · medal-cli (Terminal Client)"]
  APP["Layer 3 · medal-app (Session, Model & Memory Services)"]
  TUI["Layer 3.5 · medal-tui (Inline/Fullscreen Ratatui Engine)"]
  TOOLS["Layer 3 · medal-tools (TypedTool Toolpack)"]
  ADAPT["Layer 2 · medal-store · medal-provider · medal-sandbox"]
  CORE["Layer 1 · medal-core (Functional Core & 6 Port Traits)"]
  PROTO["Layer 0 · medal-protocol (Zero-Runtime IR & Control Protocol)"]

  BOOT["Layer 4 · medal-bootstrap (Default Adapters)"]
  CLI --> BOOT
  BOOT --> APP & TOOLS & ADAPT & CORE & PROTO
  CLI --> APP & TUI & TOOLS & ADAPT & CORE & PROTO
  APP & TUI & TOOLS & ADAPT --> CORE & PROTO
  CORE --> PROTO
```

嵌入 Rust 客户端时，使用 [medal-bootstrap 的 Client](crates/medal-bootstrap/src/client.rs) 获取默认装配。需要接入自有运行环境时，实现 [medal-app 的 SessionHost](crates/medal-app/src/session.rs)。[独立客户端集成测试](crates/medal-bootstrap/tests/native_client.rs) 演示了不加载终端组件的完整会话。

---

## 文档导航

| 文档 | 内容 |
| :--- | :--- |
| **[安装与构建指南](docs/installation.zh-CN.md)** | 一键脚本参数、平台与产物矩阵、SHA-256 校验、Cargo 安装与源码构建 |
| **[富终端 TUI 与斜杠命令指南](docs/tui-and-commands.zh-CN.md)** | Inline/Fullscreen 交互、全部快捷键、`@path`/`!shell` 语法、40 个斜杠命令与 Agent Skills / 会话管理 |
| **[委托审批指南](docs/agent-approval.zh-CN.md)** | 配置独立审批模型或外部 CLI、测试连通性、查看审批记录与迁移旧配置 |
| **[安全模型、网关接入与配置参考](docs/configuration-and-security.zh-CN.md)** | OS 沙箱与探测顺序、凭据隔离、`config.toml`/`.medal.toml`、自定义网关、`models.dev` 与运行时细则 |
| **[中文架构研读指南](docs/design.zh-CN.md)** · **[English Spec](docs/design.md)** | 分层架构、6 大 Port Trait、DAG 会话模型与线协议设计 |
| **[架构路线与演进](docs/architecture-roadmap.zh-CN.md)** · **[架构图](docs/architecture.excalidraw)** | 应用层职责、控制面确认机制与可视化交互架构图 |
| **[长会话性能基准](docs/long-session-performance.zh-CN.md)** · **[存储性能](docs/storage-performance.zh-CN.md)** | 长会话渲染延迟与存储索引基准测试数据 |

---

## 开发与质量门禁

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked
```

## 许可证

本项目采用 [MIT 许可证](LICENSE)，第三方组件声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
