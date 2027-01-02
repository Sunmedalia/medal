# Medal Desktop

**纯 Rust 裸 GPUI 0.2.2 自绘原生桌面客户端 / Pure-Rust Bare-GPUI Native Desktop Client**

## 定位与架构 / Positioning

- **裸 GPUI `0.2.2` 自绘**：不依赖 WebView/Electron，也不引入第三方 GPUI 组件库，全部视图、文本编辑器、Markdown、Diff 与弹窗均由原生 GPUI 原语绘制。
- **零 IPC 进程内直连**：直接嵌入 [`medal_bootstrap::client::Client`](../crates/medal-bootstrap/src/client.rs) 运行完整 Medal 内核（DAG 事件溯源会话、三大 LLM 线协议、Agent Skills、OS 级 Seatbelt/bwrap 沙箱），与 CLI 共享 `~/.medal/` 配置与会话存储。
- **严格依赖隔离**：绝不依赖 `medal-tui` 或 `medal-cli`（由 [`.github/workflows/desktop.yml`](../.github/workflows/desktop.yml) 持续守卫）。
- **零 `unsafe` 隔离工作空间**：全工作空间强制 `#![forbid(unsafe_code)]`，拥有独立的 [`desktop/Cargo.toml`](Cargo.toml) 与 [`desktop/Cargo.lock`](Cargo.lock)（根 `Cargo.toml` 中通过 `exclude = ["desktop"]` 隔离，不影响 CLI 主工作空间构建）。

---

## 快速开始（macOS Apple Silicon） / Quick Start

前置环境：macOS 13.0+、Rust `stable`（Edition 2024，1.88+）与 Xcode Command Line Tools（`xcode-select --install`）。

在**仓库根目录**运行：

```bash
cargo run --manifest-path desktop/Cargo.toml --release -- [workspace_path]
```

- `[workspace_path]` 为可选的初始工作目录；省略时优先打开最近使用的工作区或当前目录。
- 首次启动未配置模型密钥时会自动弹出凭据配置界面；桌面界面偏好独立保存在 `~/.medal/desktop.json`。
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
| `Cmd+N` | 新建工作区标签页 / New workspace tab |
| `Cmd+W` | 关闭当前标签页（优雅释放会话锁） / Close active tab |
| `Cmd+P` | 打开模型与思考强度模糊切换器 / Open model & thinking effort picker |
| `Cmd+B` | 切换左侧工作区与会话侧边栏 / Toggle left sidebar |
| `Cmd+I` | 切换右侧检查器抽屉（Changes / Context / Timeline） / Toggle right inspector |
| `Cmd+,` | 打开设置弹窗 / Open settings modal |
| `Cmd+Shift+F` | 聚焦侧边栏会话搜索框 / Focus sidebar session search |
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
