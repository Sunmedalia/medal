# Medal Desktop

**纯 Rust 裸 GPUI 0.2.2 自绘原生桌面客户端 / Pure-Rust Bare-GPUI Native Desktop Client**

## 定位与架构 / Positioning

- **裸 GPUI `0.2.2` 自绘**：不依赖 WebView/Electron，也不引入第三方 GPUI 组件库，全部视图、文本编辑器、Markdown、Diff 与弹窗均由原生 GPUI 原语绘制。
- **零 IPC 进程内直连**：直接嵌入 [`medal_bootstrap::client::Client`](../crates/medal-bootstrap/src/client.rs) 运行完整 Medal 内核（DAG 事件溯源会话、三大 LLM 线协议、Agent Skills、OS 级 Seatbelt/bwrap 沙箱），与 CLI 共享 `~/.medal/` 配置与会话存储。
- **严格依赖隔离**：绝不依赖 `medal-tui` 或 `medal-cli`（由 [`.github/workflows/desktop.yml`](../.github/workflows/desktop.yml) 持续守卫）。
- **零 `unsafe` 隔离工作空间**：全工作空间强制 `#![forbid(unsafe_code)]`，拥有独立的 [`desktop/Cargo.toml`](Cargo.toml) 与 [`desktop/Cargo.lock`](Cargo.lock)（根 `Cargo.toml` 中通过 `exclude = ["desktop"]` 隔离，不影响 CLI 主工作空间构建）。

---

## 工作台设计（v2） / Workbench Overview (v2)

- **单会话原生多窗口模型（Codex / Claude 风格） / Single-Session-Per-Window Model**：
  - 未传入路径时先显示项目选择页，可打开文件夹、最近项目或历史会话。选择前不会创建会话、启动终端或索引目录。每个窗口对应一个工作区与一条活跃会话。
  - `Cmd+N` 在当前窗口开启新会话，`Cmd+Shift+N` 打开新窗口，`Cmd+W` 关闭当前窗口并立即释放会话写锁；在其他窗口点击已被占用的会话时自动聚焦原窗口。
- **清爽标题栏、侧边栏与输入控制 / Clean Titlebar, Sidebar & Composer**：
  - **Titlebar**：`40px` macOS 融合透明标题栏，左侧提供侧边栏切换（收起时附带新建会话入口），右上角仅保留工作台开关。
  - **Sidebar**：顶部并排显示 New Chat 和 Open Folder，下方提供 **Threads / Files** 分段切换：
    - **Threads**：按工作区分组的折叠会话列表、实时搜索、悬停重命名/导出/删除。
    - **Files**：延迟加载的虚拟化工作区文件树，支持模糊过滤、隐藏文件开关、Git 状态标记、内联新建文件/文件夹与重命名、二次确认删除、一键 `@path` 引用/附加入聊天框，以及点击文件在右侧工作台打开语法高亮只读预览。
    - 底部统一放置 Settings 入口。
  - **Composer**：支持多行编辑、macOS CJK IME 完整组合输入保护、`@path` 模糊文件引用与图片粘贴/拖拽，底部同一行放置 **Policy Mode**、**Model · Effort**、上下文用量环和发送按钮。模型列表优先显示当前模型和已配置的模型，可按模型或供应商搜索。权限菜单支持上下键选择、回车确认和 Esc 关闭。点击下方项目名可选择文件夹，点击分支向上弹出分支面板，可直接搜索、切换或新建本地分支。点击右下角的用量环或 Token 数值，向上展开任务、Token 分解与手动压缩。
  - **会话导航**：悬停在聊天区右侧滚动条，预览每轮提问和回复，点击刻度跳转。悬停在自己的消息上，选择 Edit 复制原文到输入框，或选择 Rewind 从该轮之前分叉并回填原文。Rewind + files 需确认后才恢复文件。
- **统一设置中心 / Settings Center (`Cmd+,`)**：
  - 未选择项目时可调整外观，打开项目后可配置其余选项。各分类独立于聊天区滚动，切换分类后回到顶部。模型默认值、审批策略、沙箱默认值和运行偏好可用底部按钮或 `Cmd+S` 保存。自定义模型和审批器配置使用各自的保存按钮。
  - **Appearance**：主题模式（`System` / `Dark` / `Light`）与后台桌面通知开关，实时持久化至 `~/.medal/desktop.json`。
  - **Models**：内置与自定义 Provider 凭据/网关认证、默认模型与思考强度、`models.dev` 在线目录同步以及 `[models.<id>]` 自定义模型管理。
  - **Approver**：委派审批策略（`human` 或外部 CLI / Agent / Command 评审器配置）与连通性测试。
  - **Sandbox**：OS 级进程沙箱状态，以及可写路径、开发缓存、`.git` 写入与敏感文件规则配置。
  - **Permissions**：静态权限规则增删、项目 `.medal.toml` 信任授权与配置热重载。
  - **Runtime**：已发现 Agent Skills、项目记忆文件（`MEDAL.md` / `AGENTS.md` / `CLAUDE.md`）、运行护栏与 `[resume]` 恢复偏好。
- **右侧工作台 / Right Developer Workbench (`Cmd+I`)**：
  - **Changes**：当前会话文件变更追踪、统一 Diff 预览与单文件/批量恢复。
  - **Git**：可搜索和切换本地分支，输入新名称后点击 `+ Create` 从当前 HEAD 新建并切换。保留 Git 自身的冲突保护。面板还提供上游状态、工作区文件与提交历史 Diff、GitHub PR 状态查看与内联创建（基于 `gh`），以及按 `Uncommitted` / `Base` / `HEAD` 触发的 **AI Code Review**。
  - **Terminal**：持续运行的本地 PTY，工作目录默认为当前项目。支持交互式输入、滚动回看、选区复制和粘贴。切换标签或收起右栏会保留 shell，切换工作区或关闭窗口会结束它。点击右上角展开按钮可铺满工作区。有后台任务时，可展开 Background Jobs 查看和管理。

---

## 快速开始（macOS Apple Silicon） / Quick Start

前置环境：macOS 13.0+、Rust `stable`（Edition 2024，1.88+）与 Xcode Command Line Tools（`xcode-select --install`）。

在**仓库根目录**运行：

```bash
cargo run --manifest-path desktop/Cargo.toml --release -- [workspace_path]
```

- `[workspace_path]` 为可选的初始工作目录；省略时打开项目选择页，可从最近项目、文件夹选择器或侧边栏历史会话进入工作区。
- 首次启动若未配置模型凭据，不会弹出阻塞弹窗，打开项目后，可在欢迎界面或输入框直接点击进入 `Settings -> Models` 完成配置；桌面界面偏好独立保存在 `~/.medal/desktop.json`。
- 可通过环境变量 `MEDAL_LOG` 调整日志级别（默认 `warn`，例如 `MEDAL_LOG=medal_desktop=debug`）。

---

## 打包 `Medal.app` 与 `.dmg` / macOS App Bundle & DMG

使用 POSIX 打包脚本 [`desktop/scripts/bundle-macos.sh`](scripts/bundle-macos.sh)：

```bash
# 构建 release 二进制并生成 desktop/dist/Medal.app
sh desktop/scripts/bundle-macos.sh

# 构建并同时生成压缩镜像 desktop/dist/Medal-<version>.dmg（内置 /Applications 软链）
sh desktop/scripts/bundle-macos.sh --dmg

# 常用参数示例
sh desktop/scripts/bundle-macos.sh --debug --output-dir /tmp/medal-bundle
sh desktop/scripts/bundle-macos.sh --skip-build --dmg
```

脚本会自动从 `desktop/Cargo.toml` 读取版本号、渲染 [`desktop/assets/Info.plist.tmpl`](assets/Info.plist.tmpl)，并在检测到 macOS `sips` 与 `iconutil` 时从 [`docs/assets/icon.png`](../docs/assets/icon.png) 生成 `Medal.icns`（缺失时自动跳过并给出提示）。

---

## 快捷键 / Keyboard Shortcuts

| 快捷键 / Shortcut | 功能 / Action |
| :--- | :--- |
| `Cmd+N` | 在当前窗口新建对话 / Start a new chat in current window |
| `Cmd+Shift+N` | 打开新的独立工作窗口 / Open a new Medal Desktop window |
| `Cmd+W` | 关闭当前窗口（优雅释放会话锁） / Close active window |
| `Cmd+O` | 打开原生目录选择器切换工作区 / Open workspace folder picker |
| `Cmd+P` | 打开模型与思考强度模糊切换器 / Open model & reasoning effort picker |
| `Cmd+B` | 切换左侧会话与工作区侧边栏 / Toggle left sidebar |
| `Cmd+Shift+E` | 打开/切换侧边栏文件管理器 / Toggle sidebar file manager |
| `Cmd+I` | 切换右侧工作台（Changes / Git / Terminal / File Preview） / Toggle right developer workbench |
| `Cmd+,` | 打开设置中心 / Open Settings Center |
| `Cmd+Shift+F` | 聚焦侧边栏搜索/过滤框 / Focus sidebar thread search or file filter |
| `Shift+Tab` | 循环切换审批策略模式 / Cycle approval policy mode |
| `Enter` / `Shift+Enter` | 发送消息（运行中发送 Steer 引导） / 插入换行（Send or steer / Insert newline） |
| `Esc` | 关闭当前弹窗或取消运行中的对话轮次 / Dismiss modal or cancel active turn |

---

## 开发验证 / Verification Commands

在仓库根目录执行桌面工作空间全量质量门禁：

```bash
# 格式检查
cargo fmt --manifest-path desktop/Cargo.toml --all -- --check

# Clippy 静态检查（全目标，零警告）
cargo clippy --manifest-path desktop/Cargo.toml --workspace --all-targets --locked -- -D warnings

# Rustdoc 文档检查（零警告）
RUSTDOCFLAGS="-D warnings" cargo doc --manifest-path desktop/Cargo.toml --workspace --no-deps --locked

# 单元与 GPUI 集成测试
cargo test --manifest-path desktop/Cargo.toml --workspace --locked

# 打包脚本 POSIX 语法与静态检查
sh -n desktop/scripts/bundle-macos.sh
shellcheck --shell=sh desktop/scripts/bundle-macos.sh
```

---

## Linux 编译前置依赖 / Linux Build Prerequisites

虽然 Medal Desktop 首要面向 macOS，但 CI（`ubuntu-24.04`）会持续验证 Linux 跨平台编译兼容性。在 Ubuntu / Debian 系发行版上编译或执行 `cargo check` 前需安装以下开发头文件：

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  pkg-config \
  libxkbcommon-dev \
  libxkbcommon-x11-dev \
  libwayland-dev \
  libxcb1-dev \
  libvulkan-dev \
  libfontconfig1-dev

cargo check --manifest-path desktop/Cargo.toml --workspace --all-targets --locked
```
