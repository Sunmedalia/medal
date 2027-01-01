# 安全模型、网关接入与配置参考

本文档详细介绍 `medal` 的 OS 级沙箱机制、凭据隔离边界、配置文件结构、自定义网关与 `models.dev` 目录同步以及运行时行为细则。

---

## OS 级安全沙箱

`medal` 默认启用 OS 级进程沙箱，并结合路径防逃逸（`WorkspacePathGuard`）与分级策略链（`PolicyMode`）构成不可绕过的安全红线：

- **macOS**：直接使用系统内建的 `/usr/bin/sandbox-exec`（Seatbelt），采用 `-D` 参数化 SBPL 策略并默认只读保护 `.git`、`.medal` 与 `.medal.toml`；配置 `allowed_domains` 时仅放行白名单代理的精确单端口，不再宽泛放行整个 `localhost:*`。
- **Linux**：主路径使用 Bubblewrap（`bwrap` 或仓库托管静态 `medal-bwrap`），叠加单二进制内置 Seccomp-BPF 过滤（阻断 `ptrace`/`io_uring`/`bpf`/`mount` 等高危系统调用）并默认只读保护 `.git`、`.medal` 与 `.medal.toml`；配置 `allowed_domains` 时在 `--unshare-net` 隔离网络命名空间内通过 UDS 隧道桥接宿主机域名白名单代理；在禁用 `CLONE_NEWUSER` 的 Docker/K8s 容器中自动降级为内置单二进制自派发 Landlock LSM + Seccomp-BPF 内核沙箱（不再在缺少真实内核执行器时伪装已启用 OS 沙箱）。
  - 通过 `install.sh` 在 Linux 安装时会自动落盘 `medal-bwrap`；
  - 通过 `cargo install` 安装或缺少系统 `bwrap` 时，可运行 `medal sandbox install`（或在 TUI `/doctor` 中一键安装）将静态 `medal-bwrap` 安装至 `~/.medal/bin/medal-bwrap`。
- **Linux `bwrap` 探测优先级与 Ubuntu 24.04+ AppArmor 兼容**：
  1. `MEDAL_BWRAP_PATH`
  2. 系统 `/usr/bin/bwrap` / `/bin/bwrap`
  3. `PATH` 中的 `bwrap`
  4. 与 `medal` 同目录的 `medal-bwrap`
  5. `~/.medal/bin/medal-bwrap`
  6. `PATH` 中的 `medal-bwrap`

  优先选用系统 `/usr/bin/bwrap` 以兼容默认开启 `apparmor_restrict_unprivileged_userns=1` 的 Ubuntu 24.04+。若缺少可用沙箱后端，会话将拒绝启动；仅当你完全信任工作区且明确接受不受 OS 约束时，才应显式传入 `--no-sandbox` 或 `--sandbox danger-full-access`。

### 凭据隔离、单次命令提权与细粒度策略

- **权限模式与真 YOLO 模式**：提供 5 档清晰权限模式（均兼容历史别名）：
  - `plan`：只读规划与调研（OS 沙箱开启）；
  - `standard`（默认）：写入与 Shell 均走策略链与人工确认（OS 沙箱开启）；
  - `auto-edit`：自动放行工作区文件读写，Shell/网络/MCP 仍需确认（OS 沙箱开启）；
  - `auto`（别名 `full-auto` / `bypass-approvals`）：在 OS 沙箱内跳过 `Ask` 人工弹窗，保留 `Deny`/`HardDeny` 与沙箱越权确认；
  - `yolo`（对标 Codex `--yolo` / `--dangerously-bypass-approvals-and-sandbox`，兼容 `--dangerously-skip-permissions` 与历史旧名 `dangerously-bypass-all`）：跳过 `Ask` 与软 `Deny` 且**彻底解除 OS 进程沙箱限制**（仍保留内核级 `HardDeny` 防灾难误删红线）。交互会话中首次通过 `/yolo` 或 `/mode yolo` 开启时需要显式确认，退出 YOLO 时自动恢复原有模式与 OS 沙箱。
- **按官方端点严格隔离**：各厂商 API Key 只会自动发送至对应官方端点；自建网关需在受信任配置中显式指定 `api_key_env`，且指定后不会回退到其他密钥（`MEDAL_API_KEY` 仅作未指定时的通用备用密钥，请仅用于可信端点）。
- **只读沙箱锁定**：指定 `--sandbox read-only` 后即使同时传入 `--full-auto` 也会严格锁定为只读，会话中无法通过 `/mode`、`/plan off`、`/sandbox`、单次命令提权或 `!` 本地命令解除。
- **单次细粒度提权与原地自动审批重试**：`shell_exec` / `shell_bg_start` 支持最小权限单次覆盖参数（`allow_network`、`allow_git_write`、`extra_writable_paths`、`allow_read_paths`、`allow_unix_sockets`）以及最终兜底的 `bypass_sandbox`。所有沙箱边界放宽请求均**始终触发人工确认**（不可被会话授权或 `--full-auto` 静默跳过）。当命令在 OS 沙箱内失败且命中高置信度沙箱拦截特征时，运行时会直接弹出 `[SANDBOX RETRY]` 审批（优先推荐最小权限放宽，例如仅联网、仅放开 `.git` 元数据或单个凭据路径），操作员批准后即原地重试，无需额外消耗一轮模型往返；脱沙箱执行期间仍保留核心 LLM API Key 脱敏与进程组超时回收。
- **会话内 `/sandbox` 与 `[sandbox_policy]` 细粒度配置**：在交互会话中可通过 `/sandbox [status | git-write <on|off> | allow-write <path> | allow-read <path> | allow-socket <path> | reset]` 实时调整当前会话的沙箱边界（不改写全局配置）；如需持久化，可在 `~/.medal/config.toml` 或已信任 `.medal.toml` 的 `[sandbox_policy]` 节配置 `allow_git_write`、`extra_writable_paths`、`allow_read_paths`、`allow_unix_sockets`、`allowed_domains` 等字段。

---

## 自定义网关与 `models.dev` 目录同步

### 在 TUI 中配置提供商或自定义网关

在 TUI 中输入 `/login custom`（或在未配置密钥时按 `Enter`），选择 **Custom gateway**：

1. 输入 Base URL，按 `Tab` 粘贴 API Key，再按 `Enter` 保存；
2. Medal 会立即向该网关请求模型列表，选中模型后按 `Enter` 即可使用；
3. 默认线协议为 OpenAI Chat；如需切换协议或手填模型 ID，用 `Tab` 移动焦点、左右键选择协议，最后按 `Ctrl+S` 保存。

### 通过命令行直连 OpenAI 兼容网关

可直接传入网关根地址；Chat Completions 和 Responses 会自动补全 `/v1`，已包含 `/v1`、自定义路径前缀以及 DeepSeek 官方根路径均原样保留：

```bash
medal --base-url http://127.0.0.1:3425 --model workbuddy-ai/deepseek-v4.1-flash models list
medal --base-url http://127.0.0.1:3425 --model workbuddy-ai/deepseek-v4.1-flash run "Summarize this project"
```

### `models.dev` 公开目录同步

打开 `/login` 面板时，若本地模型目录缺失、损坏或已超过 24 小时，Medal 会在后台从 [models.dev](https://models.dev/) 下载公开目录。API Key 只用于对应提供商，目录请求不携带任何密钥。模型的上下文长度、输出限制、能力与价格优先采用显式配置与网关返回值，缺失项由目录补齐；离线时自动使用本地缓存与内置预设。

手动刷新 `~/.medal/cache/models.dev.json`：

```bash
medal models sync
```

---

## 配置文件与优先级

配置文件位于全局 `~/.medal/config.toml` 或工作区 `<workspace>/.medal.toml`。

- **项目配置信任机制**：默认忽略工作区 `.medal.toml`；确认内容可信后，通过 `medal --trust-project-config` 在本次运行启用项目配置与项目级自定义命令覆盖（`--config <path>` 仅加载显式指定的配置文件）。
- **TUI 设置写盘规则**：在 TUI 中通过 `/settings`、`/fullscreen`（`/fs`）或 `/statusbar` 修改配置时，使用 `toml_edit` 无损持久化至 `~/.medal/config.toml`（保留注释与其他键）；若启动时传入 `--config <path>` 则只写入该文件；`--ephemeral` 模式下仅内存生效不写盘。通过 `--full-auto`、`--sandbox` 或 `--no-sandbox` 指定的沙箱状态在本次会话中锁定。
- **凭据存储**：`/login` 将密钥保存到 `~/.medal/auth.json`（要求 `HOME` 为绝对路径）。更换网关地址时请重新输入密钥或先 `/logout <provider>` 移除旧凭据；若凭据文件损坏，可先用 `/doctor` 备份并修复。

配置生效优先级（由高到低）：

**CLI 参数 > 已信任项目 `.medal.toml` > 全局 `~/.medal/config.toml` > `models.dev` 缓存 > 内置预设**

### 配置示例

```toml
model = "claude-sonnet-5-6"
policy_mode = "auto-edit"
effort = "medium"
cache_ttl = "extended"
sandbox = true

[tui]
fullscreen = false
mouse_scroll = true
markdown_line_numbers = true

[tui.theme]
preset = "auto" # auto | dark | light | high_contrast | truecolor

[models."my-local-qwen"]
protocol = "open_ai_chat"
base_url = "http://127.0.0.1:11434/v1"
context_window = 128000
max_output_tokens = 16384
supports_thinking = true
preserve_reasoning_content = true
```

---

## 运行时行为细则

1. **退出码与 `-o` 输出**：`medal run` / `medal exec` / `medal -p` 在鉴权失败、模型流提前结束、耗尽 `max_turn_steps`、自动续写后仍被截断（`max_tokens`）、拒答（`refusal`）或运行时错误时返回非零退出码。仅正常完成（`end_turn`）或命中停止序列（`stop_sequence`）时写入 `-o` 文件。未完成的回合保留原文件，JSON 汇总仍包含实际 `stop_reason` 和已生成的文本。手动 `/compact` 支持 `Ctrl+C` 取消。
2. **默认免审批与 Shell 输出上限**：默认策略仅对只读 Git 查询和常见参数白名单内的 Cargo 测试/检查命令免审批，含引号、变量、重定向或未知参数一律走常规审批流程。Shell `stdout`/`stderr` 各保留最多 1 MiB 原始输出，超限保留首尾并标注省略字节数。
3. **网关 `/models` 发现与输出上限**：使用 `--base-url` 且模型未收录于本地目录时，启动前会向同一网关的 `/models` 发起最多 3 秒的一次性元数据查询以获取上下文长度、输出上限与参考单价（网关报价仅作费用估算）。每次请求默认最多生成 `16,384` Token（受模型 `max_output_tokens` 约束），可通过受信任配置中的 `max_tokens` 调整。
4. **会话持久化、自动标题与 `--ephemeral`**：新建会话（首次启动或 `/new`）采用延迟落盘，不会在发送首条消息前产生空会话文件或写锁；在交互式持久化会话中发出首条用户消息后，后台会异步调用模型生成简短会话标题（与用户输入语言一致，不覆盖手动 `/rename`）。`/rewind` 回退对话后自动将对应轮次的原始用户输入回填到输入框以便编辑重发。`/resume last` 选择当前工作区中最近的其他会话；`--ephemeral` 不写会话日志也不读写历史文件，不可用于恢复。恢复默认沿用最近模型与已保存系统提示词；可通过 `--system-prompt` / `--append-system-prompt` / `--no-memory` / `--no-skills` 在本次运行覆盖。权限由本次启动配置决定，工具被取消后会记录为错误结果。
5. **项目记忆与自定义命令**：按 `~/.medal/{MEDAL,AGENTS}.md` → Git 仓库根逐级向下至工作区的 `{MEDAL,AGENTS,AGENTS.override,CLAUDE}.md` 自动发现注入（单文件 32 KiB、总量 64 KiB 上限，`--no-memory` 可关闭）。扫描 `~/.medal/commands/**/*.md` 与 `<workspace>/.medal/commands/**/*.md` 映射为 `/dir:name` 自定义命令（单文件最大 256 KiB，支持 `$ARGUMENTS` / `$1`..`$9` / `${1:-default}`）。管道输入和 `review` 的 git diff 中的 `@path` 按原文保留，不做附件展开。
6. **跨生态 Agent Skills 与按需加载**：按优先级（低 → 高，同名覆盖）自动扫描用户级 `~/.agents/skills` < `~/.claude/skills` < `~/.medal/skills` 与项目级（Git 根逐级向下至工作区）`.agents/skills` < `.claude/skills` < `.medal/skills` 下的 `*/SKILL.md`（可通过 `--no-skills` 或 `load_skills = false` 关闭）。系统提示词仅注入精炼的 `<available_skills>` 目录（上限 16 KiB，保持 Prompt Cache 稳定），模型通过只读并发工具 `load_skill` 按需加载完整 `SKILL.md` 正文（上限 64 KiB），并通过沙箱只读白名单按需用 `read_file` 读取同目录 `references/`、`scripts/` 等附带文件（宿主机 `~/.claude` 凭据目录仍对 `shell_exec` 子进程严格拒读）。项目级 Skill 禁止越界软链接，且其 Frontmatter `mode`/`effort`/`model` 与正文 `@file` 展开严格受 `--trust-project-config` 约束；裸名 `/<skill-name>` 优先级低于内建与自定义命令，显式命名空间 `/skill:<name>` 始终可达，并可通过 `/skills [list | show <name> | reload]` 与 `medal skills [list | show <name>]` 管理。
