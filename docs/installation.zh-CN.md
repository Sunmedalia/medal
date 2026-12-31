# 安装与构建指南

本文档涵盖 `medal` 的预编译二进制安装、目标平台与产物校验、Cargo 安装以及本地源码构建方式。

---

## 一键安装（推荐）

支持 **Linux（x86_64 / ARM64）** 与 **macOS（Apple Silicon）**：

```bash
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | sh
```

脚本会自动识别操作系统与 CPU 架构、下载对应 Release 二进制并校验 `SHA256SUMS.txt` 后原子安装至 `~/.local/bin/medal`：

- **Linux（x86_64 / ARM64）**：无需 `apt` 或 `sudo`，同步自动安装仓库托管的零依赖静态沙箱 `medal-bwrap`（至同目录 `~/.local/bin/medal-bwrap`）。
- **macOS（Apple Silicon）**：直接复用系统内建 Seatbelt（`/usr/bin/sandbox-exec`），**无需额外下载任何沙箱依赖**。

### 常用安装选项

```bash
# 安装指定版本
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | MEDAL_VERSION=v0.0.8 sh

# 安装到自定义目录
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | sh -s -- --dir /usr/local/bin

# 仅补充安装 Linux 托管静态沙箱
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | sh -s -- --sandbox-only

# 跳过 Linux 沙箱下载（系统已安装 bwrap 时）
curl -fsSL https://raw.githubusercontent.com/Sunmedalia/medal/main/install.sh | sh -s -- --no-sandbox
```

---

## 支持的目标平台与产物矩阵

每次发布均通过 GitHub Release 自动构建并上传全部产物及校验清单：

| 平台 | 架构 | Target Triple | 发布产物 | 沙箱后端 |
| :--- | :--- | :--- | :--- | :--- |
| **macOS** | Apple Silicon (`arm64`) | `aarch64-apple-darwin` | `medal-<tag>-aarch64-apple-darwin` | 系统内建 Seatbelt（`/usr/bin/sandbox-exec`，免下载） |
| **Linux** | `x86_64` / `amd64` | `x86_64-unknown-linux-gnu` / `musl` | `medal-<tag>-x86_64-unknown-linux-gnu`<br/>`medal-bwrap-<tag>-x86_64-unknown-linux-musl`（附 `bubblewrap-0.11.0.tar.xz`） | 仓库托管静态 `medal-bwrap`（或系统 `bwrap`） |
| **Linux** | `aarch64` / `arm64` | `aarch64-unknown-linux-gnu` / `musl` | `medal-<tag>-aarch64-unknown-linux-gnu`<br/>`medal-bwrap-<tag>-aarch64-unknown-linux-musl` | 仓库托管静态 `medal-bwrap`（或系统 `bwrap`） |

### 手工核验 SHA-256 校验和

所有发布产物均附带 `SHA256SUMS.txt`，可在下载目录手工核验：

```bash
# Linux
sha256sum -c SHA256SUMS.txt

# macOS
shasum -a 256 -c SHA256SUMS.txt
```

第三方组件与开源许可说明见 [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)。

---

## 通过 Cargo 安装 / 本地源码编译

要求 **Rust 1.88+**（Rust Edition 2024）：

```bash
# 从 Git 仓库直接安装 CLI
cargo install --git https://github.com/Sunmedalia/medal medal-cli

# Linux 若缺少系统 bwrap 且无法使用 apt，补充安装托管静态沙箱
medal sandbox install
```

本地克隆并编译完整工作空间：

```bash
git clone https://github.com/Sunmedalia/medal.git
cd medal
cargo build --workspace
cargo run -p medal-cli -- models list
cargo run -p medal-cli -- models show claude-sonnet-5-6
```
