# medal Architecture & Engineering Design

> Visual diagram: [architecture.excalidraw](architecture.excalidraw)

## 1. Positioning

`medal` is a production-grade, extensible **AI Agent Harness** written in Rust (Edition 2024), delivered as a domain-agnostic embeddable core library (`medal-core`) paired with pluggable adapters, a standard Coding Agent toolpack (`medal-tools`), and a streaming CLI/REPL (`medal-cli`).

## 2. Core Architectural Principles

1. **Separation of Truth and View (Event-Sourced DAG vs Context Projection)**
   - Session history is an append-only DAG (`SessionEntry` with `id` and `parent_id`), never mutated in place.
   - Compaction appends a `CompactionCheckpoint` entry; `ContextProjector` projects from the latest checkpoint to `HEAD`, preserving byte-stable prefixes for Prompt Caching while keeping full auditability, replay, and arbitrary branch forking.
2. **Protocol-Driven Control Plane (`Command` / `AgentEvent`)**
   - `medal-core` has zero terminal/UI coupling. Callers hold a `SessionHandle` to send `Command`s (`Prompt`, `Steer`, `Cancel`, `ApproveTool`, `Compact`, `Fork`, `Shutdown`) and consume a lossless `AgentEvent` stream.
   - Subagents reuse the exact same `SessionRuntime` with a scoped `ToolRegistry`, stricter `PolicyEngine`, and child `CancellationToken`.
3. **Dependency Inversion & Unified Tool Pipeline**
   - External capabilities (`ModelProvider`, `Tool`, `ToolProvider`, `SessionStore`, `ExecutionSandbox`, `Hook`, `CompactionStrategy`) are defined as Port Traits in `medal-core`.
   - All tools (built-in, MCP remote, subagent) pass through one deterministic pipeline:
     `Schema Validation -> PreToolUse Hooks & Tracing -> PolicyEngine (Composable Policy Chain + PolicyMode Bypass) -> ExecutionSandbox -> Tool::execute -> Output Truncation/Spill -> PostToolUse Hooks`.
   - `PolicyEngine` merges pluggable `Policy` implementations (`RulePolicy`, `ProtectedPathPolicy`, `ShellPrefixPolicy`, `DenyNestedSubagentPolicy`, or custom user policies) with `Abstain` / `HardDeny` semantics and graded `PolicyMode`s (`Plan`, `Standard`, `AutoEdit`, `BypassApprovals`, `Yolo`) where `HardDeny` cannot be bypassed and `Command::SetPolicyMode` changes are audited in the session log.
   - `ToolScheduler` partitions tool calls into maximal contiguous runs of `ReadOnlyParallel` (concurrent `join_all`) separated by `MutatingSerial` barriers to preserve causal ordering.

## 3. Workspace Layering (Acyclic DAG)

| Layer | Crate | Responsibility |
| --- | --- | --- |
| 0 | `medal-protocol` | Pure wire-agnostic types, Strong IDs, Canonical IR, DAG schema (`serde`-only) |
| 1 | `medal-core` | Port Traits, Functional Core (DAG state, projector, policy, scheduler), Imperative Shell (`AgentRuntime`, subagent spawner) |
| 2 | `medal-store` | `JsonlSessionStore` (crash-safe append-only log) & `MemorySessionStore` |
| 2 | `medal-provider` | 3 wire protocols (`Anthropic` 2026-10-21, `OpenAI Responses`, `OpenAI Chat`/DeepSeek) + declarative dialect switches + `models.dev` catalog & pricing |
| 2 | `medal-sandbox` | Workspace path confinement, macOS built-in Seatbelt & Linux Bubblewrap (`bwrap` / hosted static `medal-bwrap`) discovery, health probing & `.git` RO protection, `NoopSandbox` |
| 2 | `medal-mcp` *(Phase 2)* | MCP stdio / Streamable HTTP `ToolProvider` |
| 3 | `medal-tools` | Coding toolpack (`read_file`, `write_file`, `edit_file`, `glob`, `grep`, `shell_exec`, `spawn_subagent`) via `TypedTool` |
| 3 | `medal-app` | Session recovery and history, model and credential selection, command workflows, runtime reconfiguration and request-specific confirmation of live settings |
| 3 | `medal-tui` | Terminal input, rendering and transcript views |
| 4 | `medal-bootstrap` | Launch options, default adapters, reviewer construction and in-process client |
| 5 | `medal-cli` | Terminal arguments, presentation, streaming REPL and one-shot commands |

### Turn execution and live settings

`TurnProgress` checks the step and time budgets before each request. The model step
writes assistant blocks to the journal. Tool execution persists approval records and
paired results before processing queued user input, even when a batch is cancelled.
The finalizer handles budget exhaustion and guardrail stops.

The CLI and native client consult `medal_app::settings::PolicyConstraints` before
changing modes. Transitions into or out of YOLO replace the sandbox, policy and default
system prompt together. `medal_bootstrap::wiring::RuntimeChange` stages candidate
skills, adapters and prompts in isolation and publishes them only after Core accepts
the update via `SessionHandle::apply_runtime_update_checked`. Inside Core, runtime updates and
live setting changes execute in three explicit phases (`Prepare → Persist → Apply`):
read-only validation and audit planning run first, event reservation and journal writes
run before any in-memory mutation, and state installation is infallible. Queued
synchronous control updates whose caller has cancelled are skipped.

### Embedding a client

`medal_bootstrap::client::Client` specializes `medal_app::AppSession<NativeHost>`.
Resolve `LaunchOptions` with the catalog, trusted configuration and credential sources,
then pass a `Launch` to `Client::new_session` or `Client::resume`. Supply the same catalog,
configuration layers and auth store in the wiring options for subsequent switches.
Clients can reload disk configuration and project trust via `reload_config`, refresh
memory files and skills via `refresh_context`, manage permission rules and session
sandbox boundaries via `add_permission_rule` / `remove_permission_rule` /
`update_sandbox_policy`, and save or revoke provider credentials via
`save_provider_auth` / `remove_provider_auth`. These operations share
`medal_bootstrap::{reload, settings, accounts}` with the CLI.
Hosts may opt into `ConfigurationHost` and `CredentialHost` independently.
Check `client.configuration()` or `client.credentials()` before offering those controls.
Existing direct methods still work. Run the [offline client](../crates/medal-bootstrap/examples/headless.rs)
with `cargo run --locked -p medal-bootstrap --example headless`.

For a durable runtime change the actor validates the request and reserves any event slots
before running a host-supplied `RuntimeWrite` on a blocking worker. The host checks the
file snapshot under a lock. A conflict or a failed write leaves the running session
unchanged. If journal append fails, compensating writes run in reverse order and
report conflicts. The actor then publishes successful changes and events. Host caches
update on acknowledgement. This does not guarantee atomic recovery across a process
crash. Project trust and active model defaults remain best-effort follow-up writes.

Dropping a queued request skips its write. Once admitted, the actor finishes the commit.
The actor activates the editor's read-before-edit rule with the new tools before
publishing the revision or events. Save settings between turns. Live-only mode and
thinking changes can still defer their audit until the turn ends.

`AppSession::runtime_state()` reads the latest committed snapshot without consuming
events. Use `handle().ordered_runtime_state().await` to include earlier queued commands.
Capture its `revision` before resolving a candidate asynchronously and bind it with
`RuntimeChange::at_revision`. Core checks the revision before any write. Checked calls
return the exact commit revision even if another request has already completed.
Revisions are local to one actor lifetime. Prompt and reviewer changes advance them
even when the journal head stays fixed. Reopening the same session invalidates old tokens.

After a lost acknowledgement, the CLI and native host recover mode and thinking from
Core before editing settings. A missed adapter or prompt change blocks further cached
updates until an explicit configuration reload (`client.reload_config(None)` for native
clients). If the provider changed, reload resolves the committed target with current
credentials. Missing credentials leave a placeholder and `provider_ready() == false`.
An unchanged caller-injected provider survives a prompt-only reload.

Each client owns a single event receiver. Drain it during turns, respond to approvals and
questions, confirm file restores with the user and call `shutdown` before dropping
the session. Switching to another session increments the generation only after readiness.
The [native client test](../crates/medal-bootstrap/tests/native_client.rs) exercises this contract.

Use `handle().policy_mode()` for the effective mode and `branch_state()` for the head,
model, provider, thinking, mode and todos. Neither query projects the conversation.
Use `status()` for context usage and `snapshot()` when the client also needs rewind points.

After a fork or rewind, `medal-app` plans policy and sandbox restoration from the live
branch. `medal-bootstrap` installs the adapters without recording extra setting changes.
If a provider cannot be configured, the terminal can install a placeholder and prompt
for login or model selection. The native client closes the session on failure.
Both clients stop the session if they cannot apply the required runtime changes.

The CLI and native client use `SessionChange` to distinguish a new session, a switch
and a same-ID reload. `PreparedSwitch` holds the state used to resolve the model,
policy and sandbox. Bootstrap prepares the provider and runtime before publishing
the new event receiver and advancing its generation. If preparation fails, the
existing actor and generation remain usable.

A same-ID reload requires a persistent session in the same directory and workspace.
The idle Core actor checks the session ID, head and log length together using
`SessionRevision` before transferring its writer lease. An intervening rewind can
return to the same head with a longer log, so checking only the head would be unsafe.
A successful handoff retires the original actor. If startup then fails, reopen
the persisted session. See the [cross-client test](../crates/medal-cli/tests/live_config_guardrails.rs).

Workspace previews project turn boundaries and successful tool calls. The idle actor
serializes a confirmed restore with turns and session handoffs. Disk sessions record
progress in `<session-id>.snapshots/restore-v1.json`. Each replacement is checked individually.
A batch can partially succeed. Opening a session only reports pending work. Review
`changes`, then confirm the same selection to retry, or use `forget_restore` to discard
the checkpoint without modifying files or chat. Joint rewind moves HEAD only after
the restored files have been rechecked.

The actor dispatches messages and task completion. Dedicated modules manage settings,
titles, branch snapshots and task lifecycle. The turn loop owns ordering and delegates
continuation decisions to `TurnProgress`. An idle persisted actor can hand its journal state
and writer lease directly to its replacement after checking the expected HEAD and log length.
A successful handoff consumes the old actor. If startup subsequently fails, resume from disk.
The event schema and persisted log format are unchanged.

## 4. Rust Engineering Standards

- **Edition**: Rust 2024 (`resolver = "3"`).
- **Safety & Panics**: `unsafe_code = "forbid"`; `clippy::unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro` denied in all non-test library code.
- **Typed Errors**: `thiserror` in every library crate; explicit distinction between retryable/overflow `ProviderError` and model-recoverable vs control-flow `ToolError`.
- **Prompt Cache Determinism**: `ToolRegistry` uses `BTreeMap` so serialized tool schemas are always sorted identically.
- **Typed Tools**: `TypedTool` + `schemars` derive JSON Schema directly from deserialization structs so runtime schemas and argument parsing cannot drift.
- **Cancellation & Deadlock Safety**: Actor top-level `tokio::select!` polls `Command` concurrently with active Turn execution, resolving human-in-the-loop approvals via `oneshot` channels and cascading cancellation via hierarchical `CancellationToken`s.

## 5. Implementation Milestones

- **M1** *(Done)*: Workspace scaffold + `medal-protocol` + `medal-core` Port Traits & Functional Core.
- **M2** *(Done)*: Composable `Policy` + graded `PolicyMode` bypass refactor, `medal-core` async `AgentRuntime`, 6-step tool pipeline, `truncation`, `compaction`, `SubagentSpawner`, `medal-store` (`JsonlSessionStore` / `MemorySessionStore`), deterministic replay & resume/fork integration tests.
- **M3** *(Done)*: `medal-provider` (3-protocol adapters: Anthropic 2026-10-21 / Claude 5.6, OpenAI Responses / GPT-6.3 Astra with stateless `reasoning.encrypted_content`, OpenAI Chat / DeepSeek V4.1 Flash `reasoning_content` preservation, and `ModelPreset`), `medal-sandbox` (canonical workspace path guard + macOS Seatbelt & Linux Bubblewrap `bwrap` with `.git` read-only protection + `NoopSandbox`), `medal-tools` (7 `TypedTool` coding tools + `CodingToolpack`).
- **M4** *(Done)*: `medal-provider::catalog` (`models.dev/api.json` parser, dialect inference, USD pricing estimator), `medal-cli` composition root (4-tier config precedence, `~/.medal/cache/models.dev.json` cache & `models sync`, streaming REPL with slash commands & Ctrl-C turn interrupt, interactive approvals, one-shot `run`, `sessions list/show`), E2E tests, and updated README.
