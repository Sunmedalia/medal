# 委托 Agent 审批

Medal 默认使用原有人工审批流程。要让另一个模型逐次判断命令，可以在 `~/.medal/config.toml` 中定义审批器，再按需启用。也可以通过 `--config` 指定可信配置文件。即使已信任项目，自动加载的 `.medal.toml` 也不能指定审批器。

## 在 TUI 选择审批模型

打开 `/settings`，进入 **Safety & Runtime → Approver**，或直接输入 `/approver`。在回合之间用 ↑ / ↓ 选择，Enter 确认，Esc 取消。

- **Human** 恢复人工审批。
- **Medal model** 从 Medal 中已配置的模型选择一个独立审批模型，使用用户级凭据与网关。
- 已配置的命名审批器（含 `type = "cli"` 和 `type = "command"`）也会自动出现在菜单里，可以直接选择。

选择后立即生效，执行模型保持不变。默认保存至 `~/.medal/config.toml`，显式指定 `--config` 时保存到该文件，`--ephemeral` 仅更改当前会话。图形菜单管理 `tui-medal`。直接输入带名字的 `/approver <name>` 只切换当前会话，输入 `/approver test [name]` 可以立即对任意审批器做一次模拟审批请求的连通性测试。

## 接入任意外部 Agent（让 Medal 帮你配，或 `type = "cli"` 通用配置）

Medal 不再硬编码绑定特定第三方 Agent CLI，而是提供自描述的 `medal approver` 子命令（`schema` / `test` / `add` / `list` / `remove`）和通用零脚本 `type = "cli"` 类型。你可以直接告诉 Medal（例如“帮我把本机的 codex / pi / claude / opencode / gemini 接入审批器”），Medal 会按以下步骤准确完成：

1. 运行 `medal approver schema` 获取准确配置规范，并检查目标 CLI 的 `--help` 确认本机版本的非交互与禁用工具参数；
2. 运行 `medal approver test --command <cli> --arg ...` 模拟请求测试，若参数或输出有误会直接返回退出码、stderr 与 stdout 预览用于修正；
3. 验证通过后通过 `medal approver add <name> --command <cli> --arg ...` 原子写入 `~/.medal/config.toml`（不覆盖其他配置和注释，可加 `--dry-run` 仅预览 TOML，或加 `--use` 设为默认）；
4. 在当前会话运行 `/config reload` 和 `/approver <name>` 立即生效（自定义审批器也会自动出现在 `/approver` 菜单里）。

`type = "cli"` 核心特性：

- `command` 可以直接写命令名（自动在工作区外的 `PATH` 中查找），也可以写绝对路径。
- Medal 会自动注入内置的审批系统提示词和 JSON 输出约束，并且兼容返回被 ` ```json ... ``` ` 包裹的响应：
  - 若 `args` 中包含 `{system_prompt}`（原样字符串）或 `{system_prompt_toml}`（TOML 转义字符串，适合 `-c developer_instructions={system_prompt_toml}`），Medal 会将其替换为内置提示词（以及可选的 `instructions_file`），stdin 只发送纯 JSON 请求（提示词与非可信输入严格分离）。
  - 若 `args` 中不含上述占位符，Medal 会自动在 stdin 的 JSON 前附带内置审批提示词，适合没有 `--system-prompt` 参数的 CLI。
- 默认安全传递 `HOME`、`USER`、`TMPDIR`、`XDG_*` 与过滤后的 `PATH`（排除了工作区、临时目录及可写目录）；如需 API Key 或自定义配置目录变量（如 `CODEX_HOME`、`PI_CODING_AGENT_DIR`），可通过 `pass_env` 显式放行。

```toml
# 示例 1：支持 --system-prompt 的 CLI（如 Claude Code / Pi）
[approval.providers.claude]
type = "cli"
command = "claude"
args = ["--print", "--no-session-persistence", "--tools", "", "--disable-slash-commands", "--strict-mcp-config", "--setting-sources", "", "--permission-mode", "dontAsk", "--system-prompt", "{system_prompt}", "--model", "haiku"]

# 示例 2：通过 TOML -c 传指令的 CLI（如 Codex CLI）
[approval.providers.codex]
type = "cli"
command = "codex"
args = ["exec", "--ignore-user-config", "--ignore-rules", "--skip-git-repo-check", "--ephemeral", "--sandbox", "read-only", "--web-search", "disabled", "--no-read-memories", "--no-subagents", "--disable", "shell_tool", "--disable", "hooks", "-c", "approval_policy=\"never\"", "-c", "project_doc_max_bytes=0", "-c", "developer_instructions={system_prompt_toml}", "--model", "gpt-5.4-mini", "-"]
pass_env = ["CODEX_HOME"]

# 示例 3：仅从 stdin 读取提示词的 CLI（如 OpenCode / Ollama）
[approval.providers.opencode]
type = "cli"
command = "opencode"
args = ["run", "--standalone", "--model", "openai/gpt-5.4-mini"]
```

## 检查配置与迁移旧审批器

- `medal approver list`、`schema`、`add`、`remove` 不探测执行模型网关。默认审批器指向不存在的配置时，可用 `medal approver add <name> ...` 补齐，或用 `medal approver remove <name>` 将默认值恢复为 `human`。
- `medal doctor` 检查默认审批器是否存在、超时设置和运行模式是否兼容，不启动审批程序。要检查连通性，请运行 `medal approver test <name>`。测试会实际调用审批模型或外部程序，可能产生费用。Medal 不执行模拟请求中的工具。
- 自测和正式审批使用相同的响应校验。合法的 `approve_once`、`deny` 和 `escalate` 均表示通信正常，自测退出码为 0。调用失败、超时、请求 ID 不符、理由清理后为空或字段超长时，自测返回非零退出码。测试未保存的命令参数时，`--arg`、`--pass-env` 和 `--instructions-file` 需与 `--command` 一起使用。
- 旧版 `type = "pi"`、`type = "codex"` 可以查看和删除，不能直接启用。请先按上文验证 CLI 参数，再使用原配置名运行 `medal approver add` 替换旧条目。默认选择旧审批器时，可用 `medal --approver human` 临时启动人工审批。迁移不会自动执行，原配置保留到你显式替换或移除为止。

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
