---
name: medal-guide
description: Configure and troubleshoot Medal itself—delegated approvers (external CLI agents), OS sandbox boundaries, permission rules, models/auth, sessions/fork/rewind, memory, skills, and TUI settings.
argument-hint: "[topic]"
---

# Medal Built-in Operations & Configuration Guide

Use this guide whenever the user asks to configure, extend, or troubleshoot Medal itself (approvers, external CLI agents, sandbox, permissions, models, auth, sessions, skills, memory, or TUI). Never guess TOML keys or CLI flags—verify against `medal --help` or the commands below.

## 1. Delegated Approvers (External CLI Agents & Reviewer Models)

Medal delegates `Ask` decisions for normal `shell_exec`, `shell_bg_start`, `write_file`, `edit_file`, `multi_edit`, and network requests (`allow_network` / network tools) to a separate reviewer while keeping OS sandbox and `Deny`/`HardDeny` intact.

- **Security rule**: `[approval]` can ONLY be defined in `~/.medal/config.toml` (or an explicit `--config <file>`). Auto-loaded project `.medal.toml` files cannot define approvers even with `--trust-project-config`.
- **Supported reviewer types**:
  - `human`: default interactive operator prompts.
  - `type = "agent"`: a separate Medal-configured model (`provider`, `model`, optional `instructions_file`). Can be chosen in TUI via `/approver → Medal model`.
  - `type = "cli"`: **universal zero-script external CLI agent** (`command`, `args`, optional `pass_env`, optional `instructions_file`). Works with any headless CLI agent (Claude Code, Codex, Pi, OpenCode, Gemini CLI, Ollama, etc.).
  - `type = "command"`: raw stdin/stdout JSON hook (`command` must be an absolute path outside writable workspace/temp/cache paths, `args`, `pass_env`).

### Accurate workflow to add ANY external CLI agent
1. Run `medal approver schema` to read the exact authoritative schema and rules.
2. Inspect the user's installed target CLI flags directly (e.g. `<cli> --help`, `<cli> exec --help`, `<cli> run --help`). Always choose non-interactive/print mode and disable tools, MCP, hooks, plugins, project context, and session persistence where supported.
3. Choose prompt delivery:
   - If the CLI accepts a system-prompt flag, put `{system_prompt}` (raw string) or `{system_prompt_toml}` (TOML-quoted string, e.g. `-c developer_instructions={system_prompt_toml}`) in `args`; Medal sends only the untrusted request JSON on stdin.
   - If the CLI has no system-prompt flag, omit the placeholder; Medal automatically prepends the built-in review prompt before the JSON on stdin.
   - `HOME`, `USER`, `TMPDIR`, `XDG_*`, and filtered `PATH` are passed automatically; pass API keys or custom config dirs (e.g. `CODEX_HOME`, `PI_CODING_AGENT_DIR`, `CLAUDE_CONFIG_DIR`) via `--pass-env`.
4. Test flags without touching config:
   ```bash
   medal approver test --command <cli> --arg <arg1> --arg <arg2> ... [--pass-env VAR]
   ```
   On failure, `medal approver test` prints the exact exit status, stderr, and stdout preview—use that to fix flags before saving.
5. Save atomically (preserves comments and other profiles):
   ```bash
   medal approver add <name> --command <cli> --arg <arg1> ... [--pass-env VAR] [--use]
   ```
   - Use `--dry-run` to preview the exact TOML without writing disk.
   - Note: inside Medal's OS sandbox, `~/.medal/config.toml` is read-only and external CLI auth/network may be restricted. If sandboxed, give the user the exact verified command to run via `!medal approver ...` (host shell in TUI) or their terminal, then run `/config reload` and `/approver <name>`.
6. Inspect/manage:
   - CLI: `medal approver list | schema | add | test | remove`
   - In-session: `/approver`, `/approver <name>`, `/approver test [name]`, `/approvals`
   - Top-level `[approval]` fallbacks: `timeout_secs` (1–300, default 15), `on_timeout`, `on_error`, `on_escalate`, `on_restricted` (`"deny"` or `"human"`). For interactive TUI sessions where restricted escalations should prompt the user, set `on_restricted = "human"` and `on_escalate = "human"`.

## 2. OS Sandbox & Permission Policy

- **Policy modes** (`/mode` or `--mode`):
  - `standard`: ask before workspace writes & shell (OS sandbox on).
  - `plan` (`/plan`): strict read-only planning & research.
  - `auto-edit`: auto-approve workspace edits; ask shell (OS sandbox on).
  - `auto` (`--full-auto` / `bypass-approvals`): skip `Ask` prompts inside OS sandbox (keeps `Deny`/`HardDeny`).
  - `yolo` (`/yolo` / `--yolo`): disable OS sandbox and skip `Ask`/soft `Deny` (keeps `HardDeny`; conflicts with active delegated approver).
- **Live session sandbox controls** (`/sandbox`, does not weaken `config.toml`):
  - `/sandbox status`
  - `/sandbox git-write <on|off>`
  - `/sandbox allow-write <path>` / `allow-read <path>` / `allow-socket <path>` / `reset`
- **Persistent `[sandbox_policy]` in `config.toml`**:
  - `allowed_domains = ["api.example.com"]` (domain-scoped outbound proxy without full `allow_network`)
  - `allow_git_write`, `allow_loopback`, `include_dev_caches`, `scrub_secrets`, `extra_writable_paths`, `allow_read_paths`, `allow_unix_sockets`, `pass_env`, `extra_scrub_env`
- **Linux managed sandbox**: `medal sandbox status` / `medal sandbox install` (downloads SHA-256 verified static `medal-bwrap` without `apt`).
- **Custom policy rules**: `/permissions [list | add <allow|ask|deny> <capability> [pattern] | remove <idx|id> | reset]` (persisted in `[[policy_rules]]`).

## 3. Models, Providers & Authentication

- Interactive auth: `/login [provider|custom]` and `/logout [provider]` (stored in `~/.medal/auth.json` with 0600 permissions / keychain).
- Model catalog & switching: `/model [id | provider/id]` (`Ctrl+P`), `/models [list [provider] | show <id> | sync]`, `/effort [low|medium|high|xhigh|max|off]`.
- Custom gateways & models in `~/.medal/config.toml`: `[models."<model-id>"]` supports `provider`, `protocol`, `base_url`, `api_key_env`, `extra_headers`, `ca_cert_path`, `proxy_url`, timeouts, and capabilities.

## 4. Sessions, DAG Branching & Context

- Session management: `/new [model]`, `/resume [id|prefix|last]` (`medal -c` / `medal resume --last`), `/sessions [all | show <id> | delete <id>]`, `/rename <title>`, `/export [path] [--json]`, `--ephemeral`.
- Use `/changes` to inspect successful built-in file edits on the active branch. Select a file for its recorded diff or a confirmed restore. Shell and subagent writes are excluded. Press Tab in the rewind picker to preview file changes since a turn. `/rewind <turn|last> files` previews file restore, `both` also rewinds chat. Applying either requires `--confirm`. Conflicts block a batch restore.
- Non-destructive DAG branching: `/fork <entry_id>`, `/rewind [turn|last]` (`Esc Esc`—restores prompt text without touching workspace files).
- Context & cost: `/compact [focus]`, `/context`, `/cost`, `/status`.

## 5. Memory, Skills, Custom Commands & Workflows

- **Memory files**: `MEDAL.md`, `AGENTS.md`, `CLAUDE.md` (user + hierarchical project); inspect/reload via `/memory [list | reload]`, generate with `/init`.
- **Agent Skills**: discovered from `~/.{agents,claude,medal}/skills/*/SKILL.md` and repo `.{agents,claude,medal}/skills/*/SKILL.md` (plus built-in skills at lowest priority; `--no-skills` disables). Manage via `/skills [list | show <name> | reload]` or `medal skills`; invoke manually via `/<skill-name> [args]`.
- **Custom Markdown commands**: `.medal/commands/*.md` and `~/.medal/commands/*.md`.
- **Shortcuts & workflow commands**: `@path` file/dir attachment, `!<cmd>` host shell, `/diff`, `/review [--uncommitted|--base <ref>|--commit <sha>]`, `/todos`, `/bg [list|stop-all]`, `/paste-image`.

## 6. TUI, Config & Diagnostics

- `/settings` (interactive editor), `/fullscreen` (`/fs`), `/statusbar [edit|balanced|rich|minimal|compact|reset]`.
- `/config [show | path | edit | reload]` (project `.medal.toml` requires `--trust-project-config`, verified by SHA-256 trust store).
- `/doctor [report | fix]` (diagnoses & repairs config, auth permissions, cache, sandbox, and logs).
- `medal update [--check]` (SHA-256 verified self-update).
