# 委托 Agent 审批

Medal 默认使用原有人工审批流程。要让另一个模型逐次判断命令，可以在 `~/.medal/config.toml` 中定义审批器，再按需启用。也可以通过 `--config` 指定可信配置文件。即使已信任项目，自动加载的 `.medal.toml` 也不能指定审批器。

## 在 TUI 选择审批模型

打开 `/settings`，进入 **Safety & Runtime → Approver**，或直接输入 `/approver`。在回合之间用 ↑ / ↓ 选择，Enter 确认，Esc 取消。

- **Human** 恢复人工审批。
- **Medal model** 从 Medal 中已配置的模型选择一个独立审批模型，使用用户级凭据与网关。
- **Pi model** 调用本机 `pi --list-models` 获取目录，使用 Pi 自己的登录状态。输入提供商或模型名进行模糊搜索。列表中的模型可能受额度和服务状态限制。
- **Codex model** 调用本机 `codex debug models` 列出可见模型，使用 Codex 自己的登录状态。输入模型名搜索。
- **Claude Code** 直接选择 `haiku` / `sonnet` / `opus`，以只读无工具模式调用本机 `claude --print`，复用 Claude Code 自己的登录状态。
- 已配置的命名审批器（含 `type = "cli"` 和 `type = "command"`）也会出现在菜单里，可以直接选择。

选择后立即生效，执行模型保持不变。默认保存至 `~/.medal/config.toml`，显式指定 `--config` 时保存到该文件，`--ephemeral` 仅更改当前会话。图形菜单管理 `tui-medal`、`tui-pi`、`tui-codex` 和 `tui-claude`。直接输入带名字的 `/approver <name>` 只切换当前会话，输入 `/approver test [name]` 可以立即对任意审批器做一次无副作用的连通性干跑测试。

## 3 行配置接入任意其他 Agent CLI（推荐：`type = "cli"`）

想接入 **Gemini CLI、OpenCode、Ollama、Aider 或任意支持 stdin 的外部 Agent**，不需要自己写包装脚本，也不需要手动复制审批提示词。在 `~/.medal/config.toml` 中添加一个 `type = "cli"` 条目即可：

- `command` 可以直接写命令名（自动在工作区外的 `PATH` 中查找），也可以写绝对路径。
- Medal 会自动注入内置的审批系统提示词和 JSON 输出约束，并且兼容返回被 ` ```json ... ``` ` 包裹的响应：
  - 若 `args` 中包含 `{system_prompt}`，Medal 会将其替换为内置提示词（以及可选的 `instructions_file`），stdin 只发送纯 JSON 请求（提示词与非可信输入严格分离）。
  - 若 `args` 中不含 `{system_prompt}`，Medal 会自动在 stdin 的 JSON 前附带内置审批提示词，适合没有 `--system-prompt` 参数的 CLI。
- 默认安全传递 `HOME` 与过滤后的 `PATH`（排除了工作区及可写目录）；如需额外环境变量，可通过 `pass_env` 显式放行。

以下是常见 Agent 的现成模板（按本机实际 CLI 参数微调即可）：

```toml
# 1. Claude Code（也支持直接用内置 type = "claude" 或在 /approver 菜单里选）
[approval.providers.claude-haiku]
type = "claude"
model = "haiku"
# command = "/opt/homebrew/bin/claude"

# 2. Gemini CLI（示例）
[approval.providers.gemini]
type = "cli"
command = "gemini"
args = ["-p", ""]
# pass_env = ["GEMINI_API_KEY"]

# 3. OpenCode（示例）
[approval.providers.opencode]
type = "cli"
command = "opencode"
args = ["run", "--standalone", "--model", "openai/gpt-5.4-mini"]

# 4. 本地 Ollama（示例，无需 API Key）
[approval.providers.local-qwen]
type = "cli"
command = "ollama"
args = ["run", "qwen2.5-coder:7b"]
```

保存后在 Medal 里执行 `/config reload`（或重启），再运行测试与启用：

```text
/approver test gemini
/approver gemini
```

配置好之后，所有自定义条目也会自动出现在 `/approver` 交互菜单中。

## 用 Claude Code 进行审批

确认本机已登录 Claude Code（`claude auth status`），即可直接从 `/approver → Claude Code` 选择 `haiku`、`sonnet` 或 `opus`，或手动在 `~/.medal/config.toml` 配置 `type = "claude"`（模型可填别名或完整模型 ID）。

每次审批启动独立的 `claude --print --no-session-persistence --tools "" --disable-slash-commands --strict-mcp-config --setting-sources "" --permission-mode dontAsk --permission-prompts none`，禁用工具、斜杠命令、MCP、Hooks 与项目配置，并通过 `--system-prompt` 与 stdin 隔离非可信 JSON 请求。继承 `HOME`、`CLAUDE_CONFIG_DIR` 与过滤后的 `PATH`。

## 用 Codex 进行审批

运行 `codex login status` 确认已登录，再从 `/approver → Codex model` 选择模型。也可手动设置，示例中的模型名请替换为本机 `codex debug models` 返回的可用 slug。

```toml
[approval]
provider = "tui-codex"
timeout_secs = 30

[approval.providers.tui-codex]
type = "codex"
model = "example-model"
# command = "/absolute/path/to/codex"
```

每次审批启动独立的 `codex exec`，通过 stdin 发送请求。审批进程使用只读沙箱和临时会话，忽略用户配置与规则，禁用 Shell 工具、联网搜索、插件、Hooks 和子代理。它继承 HOME、CODEX_HOME 和过滤后的 PATH，审批上下文会发送给所选模型服务。Medal 不统计此进程的模型用量。

已验证 Codex CLI 0.180.0。若模型不可用、CLI 不支持所需参数或回复格式异常，默认拒绝。用 `/approvals` 查看结果，必要时以 `--approver human` 恢复人工审批。

## 用 Pi 进行审批

先在终端用 `pi --list-models` 查看可用模型。若没有凭据，运行 `pi auth login <provider>`。选择 Pi 模型后，Medal 会保存 Pi 的绝对路径、提供商和模型名。也可以手动配置，以下为示例，请替换为本机可用的组合。

```toml
[approval]
provider = "tui-pi"
timeout_secs = 30

[approval.providers.tui-pi]
type = "pi"
provider = "openai"
model = "gpt-5.4-mini"
# command = "/absolute/path/to/pi"
```

未指定 command 时，Medal 从工作区外的 PATH 目录查找 pi。每次审批用 `pi --print` 启动新进程，通过 stdin 传入请求。Medal 禁用 Pi 的工具、扩展、MCP、项目上下文、技能和会话保存。Pi 使用 HOME、PI_CODING_AGENT_DIR 以及过滤后的 PATH，不继承执行模型的 API 密钥环境变量。Pi 仍会向所选模型服务发送审批上下文。使用纯文本 JSON 返回决议，无法从中统计 Pi 的模型用量。

可通过 `/approvals` 查看近期结果。Pi 启动失败、配额不足或回复格式不正确时，按 `on_error` 处理。超时按 `on_timeout` 处理，默认都拒绝。用 `--approver human` 可临时跳过无法启动的默认审批器。

## 使用独立模型

```toml
[approval]
# 如需默认启用，取消下一行注释
# provider = "guardian"
timeout_secs = 15
on_timeout = "deny"
on_error = "deny"
on_escalate = "deny"
on_restricted = "deny"

[approval.providers.guardian]
type = "agent"
provider = "openai"
model = "gpt-5.4-mini"
# instructions_file = "~/.medal/agents/guardian.md"
```

将 provider 和 model 替换成已配置凭据的可用模型。审批器使用独立的模型请求，无工具权限，不复用执行模型的对话历史。审批模型从用户配置及认证存储解析连接，不使用执行模型的项目级网关设置。

```bash
medal --mode auto-edit --approver guardian
medal --mode standard --approver guardian exec "检查并修复失败的测试"
```

- `auto-edit` 自动处理普通工作区编辑，只有原策略需要审批的命令才会交给审批器。
- `standard` 还会审查需要确认的文件编辑。已有白名单仍生效。若希望审查某条默认放行的命令，请先为它配置显式 Ask 规则。
- `plan` 保持只读。禁用 OS 沙箱、`yolo`、`auto`、`--auto-approve` 与委托审批互斥。
- 在 REPL 中用 `/approver` 查看当前审批器，在回合之间用 `/approver guardian` 或 `/approver human` 切换。切换会清空会话授权。启动时也可用 `--approver human` 覆盖默认选择。
- `/approvals` 显示当前分支最近 50 条审批记录和对应的审批模型 Token 统计。会话日志中 `ApprovalRecorded.review` 保存委托结果，`decision` 保存最终决定。

## 通过命令 Hook 接入其他 Agent

将以下表追加到同一配置，再使用 `--approver external`。命令须指向工作区外的可信可执行文件。程序、依赖、解释器脚本和指令文件都应放在执行 Agent 无权写入的位置。

```toml
[approval.providers.external]
type = "command"
command = "/opt/medal/bin/reviewer"
args = ["review", "--json"]
# pass_env = ["REVIEW_API_KEY"]
```

每次审批直接启动一次程序，工作目录为可执行文件所在目录。程序在宿主机上运行。默认清空继承的环境，Unix 设置 PATH 为 `/usr/bin:/bin`，可用 pass_env 显式传递变量。请勿让程序执行收到的命令，也不要将凭据写入参数、返回理由或建议。

stdin 收到一个 UTF-8 JSON 对象和换行，随后关闭。下面是省略会话标识和部分沙箱信息的示例。

```json
{
  "version": 1,
  "approval_id": "01935a42-8f80-7000-8000-000000000001",
  "kind": "tool_call",
  "user_intent": "验证项目可以构建",
  "workspace_root": "/work/project",
  "recent_tools": ["read_file"],
  "tool": {"name": "shell_exec", "input": {"command": "cargo build --locked"}, "capability": "process_exec"},
  "policy": {"decision": "ask", "reason": "Shell/process execution requires operator approval", "matched_policy": "rules"},
  "sandbox": {"enabled": true, "read_only": false, "permissions": {}}
}
```

请求还包含 session_id、turn_id、call_id。recent_tools 是本回合前几批调用的工具名，最多 8 个。完整字段见 [ApprovalRequest](../crates/medal-core/src/approval.rs)。stdout 只能写一个不超过 8192 字节的 JSON 对象，进程须成功退出。原样返回本次 approval_id，禁止缓存或复用。stderr 会被丢弃。

```json
{"version":1,"approval_id":"01935a42-8f80-7000-8000-000000000001","decision":"approve_once","reason":"构建符合用户目标"}
```

可用决议为 `approve_once`、`deny`、`escalate`。reason 须非空，最多 2048 字节。拒绝时可附带最多 1024 字节的 suggestion。禁止附加其他字段。审批器不能修改参数、创建会话授权或改变策略。

## 无人值守和数据边界

默认超时 15 秒，可配置 1–300 秒。超时、异常、请求 ID 不匹配、无法判断及受限操作默认拒绝，执行模型可以尝试其他方案。四个 on_* 选项都支持 `human`，用于回退到现有交互审批。没有人工输入时请保持 `deny`。明确拒绝不会转交人工。

仅普通 shell_exec、shell_bg_start、write_file、edit_file、multi_edit 以及网络访问工具和 `allow_network` 联网请求（含仅增加联网权限的沙箱重试）的 Ask 可以委托给审批器判断。请求绕过沙箱、增加路径或套接字权限、写 Git 元数据、非联网类沙箱提权重试、受保护路径及其他工具的 Ask 都不会转发。既有会话沙箱权限仍然生效，请检查 `/sandbox`。策略 Deny 和 HardDeny 不可被审批器覆盖。

审批方会收到本轮用户文本（包括已展开的文本附件和已处理的追加指令）、完整工具参数、工作区路径及权限信息。内核会拦截常见凭据标记、缺失的任务文本以及用户文本与参数合计超过 64 KiB 的请求，但无法识别所有敏感数据。仅选择获准处理这些数据的可信审批方。模型判断可能出错，建议在独立工作区运行。
