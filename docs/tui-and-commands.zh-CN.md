# 富终端 TUI 与斜杠命令指南

在交互式 TTY 中，`medal` 默认启动 **Inline 原生滚动 TUI**（传入 `--no-tui` 可回退至经典 `rustyline` REPL），同时支持通过 `/fullscreen`（`/fs`）无缝切换交互式全屏工作区。

---

## 界面设计概览

- **启动摘要**显示 Medal 奖章、版本、模型和工作目录。少于 52 列时使用紧凑字标，少于 40 列时省去边框，目录只显示项目名。输入 `/help` 查看完整快捷键。
- **输入区**在 Auto 真彩主题下使用固定底色，其他主题使用中性细线。权限模式名称仅在状态栏显示。绕过审批时，输入提示符保留警告色。
- **补全列表**每次最多显示 6 项。输入 `/` 查看命令及用途，输入完整命令后显示参数提示。单独输入 `@` 只列出非隐藏的顶层文件和目录，继续输入可搜索已索引的隐藏文件和子目录。
- **自适应主题（Truecolor / 16 色 / NO_COLOR）**：`Auto` 预设自动探测终端 `COLORFGBG` 与 `COLORTERM=truecolor|24bit`，在真彩终端自动启用低眩光 `truecolor_dark` / `truecolor_light`；可在 `/settings` 的 **Color Theme** 中实时切换 `Auto` / `Dark` / `Light` / `High Contrast` / `Truecolor`。
- **底部状态栏**每行从左到右连续排列，默认依次显示权限模式、项目、Git 分支、模型、推理强度与上下文已用比例。空间充足时显示累计 Token 和费用。窗口变窄时优先保留安全警告、模型和上下文，使用 `/statusbar` 可自定义布局和图表，每行的 B 组紧接 A 组。
- **对话排版**在 Auto 真彩主题下为已发送的用户消息铺上与输入区一致的底色。回复使用加粗标题、悬挂缩进列表和短代码围栏。运行时显示当前阶段、耗时和 Esc 操作提示。每轮结束后根据可用宽度显示本轮耗时、输入输出量、缓存命中率和估算费用。
- **渐进式工具卡片与 Diff 预览**：Edit/MultiEdit/Write 等工具标题行内联展示 `+N -M` 变更行数与耗时；`/fullscreen` 支持原地点击展开、分步查看更多输出以及 `Ctrl+O` 双标签详情抽屉。

---

## 核心快捷键与输入语法

| 快捷键 / 语法 | 作用 |
| :--- | :--- |
| `Enter` / `Alt+Enter` | 空闲提交或执行命令；Turn 运行中 `Enter` 发送 **Steer** 即时纠偏，`Alt+Enter` 加入 **Follow-up** 排队条 |
| `Shift+Enter` / `Ctrl+J` / 行尾 `\` | 多行换行输入；大段粘贴自动折叠为 `[Pasted #N · M lines]` 胶囊，提交时无损展开 |
| `y` / `s` / `e` / `n` | 权限请求中分别表示仅允许本次、按显示的范围授权本会话、允许本次并开启 Auto-Edit、拒绝。灰色横杠代表该选项不可用 |
| `r` / `Esc` | 审批时按 `r` 输入拒绝原因，`Enter` 提交拒绝，`Esc` 返回选项。选项界面按 `Esc` 直接拒绝 |
| `PgUp` / `PgDn` | 在审批卡片（含编辑拒绝理由时）翻页查看完整 Shell 命令/权限、Diff 预览或工具参数 |
| `Shift+Tab` | 循环切换策略模式（`standard` → `auto-edit` → `plan`）；`--sandbox read-only` 下锁定只读 |
| `Ctrl+P` / `Ctrl+T` / `Alt+E` | 模糊切换模型 / 切换实时 Thinking 预览 / 在 `/fullscreen` 下用键盘展开或折叠可见条目 |
| `Ctrl+O` | 打开 Stage 2 双标签工具详情抽屉（支持搜索、换行切换、复制与溢写文件懒加载） |
| `Ctrl+Shift+C` / `Alt+C` / 鼠标拖拽 | 在 `/fullscreen` 下复制选中文本（或最近回复）；支持双/三击选词选行、滚轮滚动、点击/拖拽右侧滚动条定位；**双击右侧滚动条**可展开输入横条导览栏（悬停/滑动预览对应用户输入，点击精准跳转，`Esc` 或再次双击收起）。点击输入区的 `↓ N lines · End` 或按 `Alt+End` 可回到底部并跟随新输出 |
| `/fullscreen`（`/fs`） | 切换交互式全屏工作区并记忆状态到 `config.toml`，后续启动自动沿用（再输入 `/fs` 或通过 `/settings` 切回 Inline 模式） |
| `Esc` / `Esc ×2` | 关闭浮窗或优雅取消运行中 Turn/压缩；空闲时双击 `Esc` 打开 DAG 回退（`/rewind`）选择器（回退后自动在输入框保留原输入以便编辑重发） |
| `Ctrl+R` / `Ctrl+L` / `Ctrl+C ×2` / `Ctrl+D` | 历史反向搜索 / 清屏重绘 / 双击退出 / 空输入退出 |
| `Tab` | 模糊补全 `/commands`（含别名）、命令参数与 `@path` 工作区文件（带空格自动补全为 `@"path with spaces"`） |
| `@<path>` / `@"path with spaces"` | 经 `WorkspacePathGuard` 校验后附着工作区文件或目录清单（遵循 `.gitignore`，受大小限制） |
| `!<command>` | 挂起 TUI 并在工作区执行本地 Shell 命令，零 Token 消耗、不污染上下文 |

---

## 40 个内建斜杠命令

| 分类 | 命令 |
| :--- | :--- |
| **会话与分支** | `/new`（`/clear`）、`/resume`（`/r`）、`/sessions`（`/history`）、`/fork`、`/rewind`（`/undo`）、`/changes`、`/rename`、`/export` |
| **模型与权限** | `/model`（`/m`）、`/models`、`/login`、`/logout`、`/effort`（`/thinking`）、`/mode`、`/plan [off \| <task>]`、`/yolo [on \| off \| status]`、`/permissions`（`/perms`）、`/sandbox`（`/sbx`） |
| **[委托审批](agent-approval.zh-CN.md)** | `/approver [human \| <name> \| test [name]]`、`/approvals` |
| **上下文与账单** | `/compact [focus]`、`/context`（`/ctx`）、`/cost`（`/usage`）、`/status`、`/todos` |
| **研发工作流** | `/diff`、`/review`、`/init`、`/memory [list \| reload]`、`/skills [list \| show <name> \| reload]`（`/skill`）、`/bg`（`/jobs`）、`/paste-image` |
| **界面与诊断** | `/tools`、`/settings`、`/fullscreen`（`/fs`）、`/statusbar`、`/config`、`/doctor`、`/help [cmd]`（`/?`）、`/exit`（`/quit`、`/q`） |

> 提示：已发现的可交互 Agent Skills 也会自动注册为 `/<skill-name> [args]`（与内建或自定义命令重名时保留显式命名空间 `/skill:<name> [args]`）。

---

## 查看会话变更和回退文件

输入 `/changes` 打开当前分支的文件列表。按 ↑/↓ 选择文件，按 Enter 查看差异或单独恢复该文件。恢复新增文件会删除该文件，空文件会恢复为零字节，父目录会保留。面板中的差异来自记录的写入前后内容。要看当前 Git 工作区的差异，请用 `/diff`。

![会话变更面板](assets/session-changes.png)

双击 `Esc` 选中一轮对话，按 `Enter` 只回退对话并把原始输入放回编辑框，按 `Tab` 则查看从该轮开始的文件变更。可选择只恢复文件或同时回退对话。确认页默认选中取消。

| 命令 | 作用 |
| :--- | :--- |
| `/changes list` 或 `/changes 3` | 打印带编号的文件列表，后者从第 3 轮开始统计 |
| `/changes diff 2 3` | 查看从第 3 轮开始的列表中第 2 个文件的累计差异 |
| `/changes restore 2 3 --confirm` | 恢复同一文件，保留对话。省略轮次时使用整个分支的编号 |
| `/changes forget --confirm` | 仅清除当前会话的恢复进度，保留磁盘文件和对话 |
| `/rewind last files` | 预览上一轮涉及的文件，追加 `--confirm` 后只恢复文件 |
| `/rewind 3 both` | 预览第 3 轮至今的变更，追加 `--confirm` 后先恢复文件，再把对话回退到第 3 轮之前 |

- **范围**　只跟踪主会话的 `write_file`、`edit_file`、`multi_edit` 成功写入的文件。同一文件可连续回退到更早的轮次。Shell、子代理和外部编辑器的改动不在快照内。旧会话缺少快照时会提示，不能整批回退。
- **恢复中断**　重新打开会话只显示提示。先用 `/changes <轮次>` 检查文件，再按提示确认原命令。系统会核对分支头、所选文件和快照，跳过已恢复的文件。若要放弃剩余操作，检查工作区后执行 `/changes forget --confirm`。临时会话的进度只保存在内存中。
- **冲突**　`ready` 表示当前内容与记录相符，`restored` 表示已回到目标版本，`conflict` 表示有其他修改或无法安全访问。批量恢复会先检查所有文件及快照，再逐个文件原子替换或删除。中途写入失败时已恢复的文件会保留，对话不会回退。Plan 和只读模式只能查看。文件恢复依赖 Unix 目录句柄。
- **存储**　持久会话在会话目录下的 `<会话 ID>.snapshots/` 保存按内容去重的完整文件，删除会话时一并清理。请像保护源文件一样保护此目录。`--ephemeral` 仅在内存中保存。每个版本最多 16 MiB，超限或无法保存快照时会拒绝写入。单次恢复的前后版本合计最多 64 MiB，超出时可逐个恢复。

![会话重开时的恢复提示](assets/restore-notice.png)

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
