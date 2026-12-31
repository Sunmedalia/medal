# 富终端 TUI 与斜杠命令指南

在交互式 TTY 中，`medal` 默认启动 **Inline 原生滚动 TUI**（传入 `--no-tui` 可回退至经典 `rustyline` REPL），同时支持通过 `/fullscreen`（`/fs`）无缝切换交互式全屏工作区。

---

## 界面设计概览

- **极简上下细线（Hairline）风格**：输入框与浮窗采用上下 `─` 细线分割、无左右侧框，Inline 模式下可直接拖选终端原生 Scrollback 干净复制，不夹带边框字符。
- **模式感知细线配色**：输入框细线随当前工作模式柔和变化（`!` Local Shell、`Plan`、`AutoEdit`、`Bypass`）。
- **自适应主题（Truecolor / 16 色 / NO_COLOR）**：`Auto` 预设自动探测终端 `COLORFGBG` 与 `COLORTERM=truecolor|24bit`，在真彩终端自动启用低眩光 `truecolor_dark` / `truecolor_light`；可在 `/settings` 的 **Color Theme** 中实时切换 `Auto` / `Dark` / `Light` / `High Contrast` / `Truecolor`。
- **左右分栏状态栏**：左侧展示策略模式、沙箱状态、后台任务与 Git 分支，右侧展示模型、推理强度（Effort）、上下文占用与费用；支持通过 `/statusbar` 自由切换 1/2 行布局、图表样式与 `R1-L`/`R1-R`/`R2-L`/`R2-R` 槽位。
- **渐进式工具卡片与 Diff 预览**：Edit/MultiEdit/Write 等工具标题行内联展示 `+N -M` 变更行数与耗时；`/fullscreen` 支持原地点击展开、分步查看更多输出以及 `Ctrl+O` 双标签详情抽屉。

---

## 核心快捷键与输入语法

| 快捷键 / 语法 | 作用 |
| :--- | :--- |
| `Enter` / `Alt+Enter` | 空闲提交或执行命令；Turn 运行中 `Enter` 发送 **Steer** 即时纠偏，`Alt+Enter` 加入 **Follow-up** 排队条 |
| `Shift+Enter` / `Ctrl+J` / 行尾 `\` | 多行换行输入；大段粘贴自动折叠为 `[Pasted #N · M lines]` 胶囊，提交时无损展开 |
| `PgUp` / `PgDn` | 在审批卡片（含编辑拒绝理由时）翻页查看完整 Shell 命令/权限、Diff 预览或工具参数 |
| `Shift+Tab` | 循环切换策略模式（`standard` → `auto-edit` → `plan`）；`--sandbox read-only` 下锁定只读 |
| `Ctrl+P` / `Ctrl+T` / `Alt+E` | 模糊切换模型 / 切换实时 Thinking 预览 / 在 `/fullscreen` 下用键盘展开或折叠可见条目 |
| `Ctrl+O` | 打开 Stage 2 双标签工具详情抽屉（支持搜索、换行切换、复制与溢写文件懒加载） |
| `Ctrl+Shift+C` / `Alt+C` / 鼠标拖拽 | 在 `/fullscreen` 下复制选中文本（或最近回复）；支持双/三击选词选行、滚轮滚动及未贴底 `End` 一键回底 |
| `/fullscreen`（`/fs`） | 切换交互式全屏工作区（再输入 `/fs` 或通过 `/settings` 切回 Inline 模式） |
| `Esc` / `Esc ×2` | 关闭浮窗或优雅取消运行中 Turn/压缩；空闲时双击 `Esc` 打开 DAG 回退（`/rewind`）选择器 |
| `Ctrl+R` / `Ctrl+L` / `Ctrl+C ×2` / `Ctrl+D` | 历史反向搜索 / 清屏重绘 / 双击退出 / 空输入退出 |
| `Tab` | 模糊补全 `/commands`（含别名）、命令参数与 `@path` 工作区文件（带空格自动补全为 `@"path with spaces"`） |
| `@<path>` / `@"path with spaces"` | 经 `WorkspacePathGuard` 校验后附着工作区文件或目录清单（遵循 `.gitignore`，受大小限制） |
| `!<command>` | 挂起 TUI 并在工作区执行本地 Shell 命令，零 Token 消耗、不污染上下文 |

---

## 33 个内建斜杠命令

| 分类 | 命令 |
| :--- | :--- |
| **会话与分支** | `/new`（`/clear`）、`/resume`（`/r`）、`/sessions`（`/history`）、`/fork`、`/rewind`（`/undo`）、`/rename`、`/export` |
| **模型与权限** | `/model`（`/m`）、`/models`、`/login`、`/logout`、`/effort`（`/thinking`）、`/mode`、`/plan [off \| <task>]`、`/permissions`（`/perms`） |
| **上下文与账单** | `/compact [focus]`、`/context`（`/ctx`）、`/cost`（`/usage`）、`/status`、`/todos` |
| **研发工作流** | `/diff`、`/review`、`/init`、`/memory [list \| reload]`、`/skills [list \| show <name> \| reload]`（`/skill`） |
| **界面与诊断** | `/tools`、`/settings`、`/fullscreen`（`/fs`）、`/statusbar`、`/config`、`/doctor`、`/help [cmd]`（`/?`）、`/exit`（`/quit`、`/q`） |

> 提示：已发现的可交互 Agent Skills 也会自动注册为 `/<skill-name> [args]`（与内建或自定义命令重名时保留显式命名空间 `/skill:<name> [args]`）。

---

## 会话管理与 CLI 常用工作流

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

# 从指定 EntryId（或唯一前缀）无损分叉新分支
medal --resume <SESSION_ID_OR_PREFIX> --fork <ENTRY_ID_OR_PREFIX>

# 只读代码审查（默认进入 PolicyMode::Plan）
medal review --uncommitted
medal review --base main

# 无头脚本执行与流式 JSON 输出
echo "Summarize this diff" | medal -p --output-format stream-json
medal -m gpt-6.3-astra --effort high --full-auto exec -o summary.txt "Run tests"
```
