//! 会话活跃分支的可移植导出（Markdown / JSON）与默认导出路径计算。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use medal_core::{SessionState, SessionStore};
use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, SessionId, ToolOutputBlock};

use crate::error::AppError;

use super::history::resolve_session_id;

/// 渲染完成的单次会话导出结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedSession {
    /// 被导出的会话 ID。
    pub session_id: SessionId,
    /// 导出的活跃分支条目总数。
    pub entry_count: usize,
    /// 格式化后的 Markdown 或 JSON 字符串。
    pub content: String,
}

/// 只读加载并导出指定持久化会话的活跃分支（不抢占写锁，允许导出其他进程正在使用的会话）。
pub async fn export_persisted_session(
    store: &dyn SessionStore,
    sid: SessionId,
    as_json: bool,
) -> Result<ExportedSession, AppError> {
    let entries = store.load_entries(&sid).await?;
    let state = SessionState::from_entries(sid, entries)?;
    let branch = state.active_branch()?;
    let entry_count = branch.len();
    let content = render_export_content(&state, &branch, as_json)?;
    Ok(ExportedSession {
        session_id: sid,
        entry_count,
        content,
    })
}

/// 按 ID 或唯一前缀解析并导出持久化会话（供独立 CLI `medal sessions export` 调用）。
pub async fn export_session_by_query(
    store: &dyn SessionStore,
    query: &str,
    as_json: bool,
) -> Result<ExportedSession, AppError> {
    let sid = resolve_session_id(store, query).await?;
    export_persisted_session(store, sid, as_json).await
}

/// 计算工作区内的默认导出文件路径（`medal-export-<short_id>.md|json`）。
pub fn default_export_path(workspace_root: &Path, sid: SessionId, as_json: bool) -> PathBuf {
    let full = sid.to_string();
    let short = &full[..full.len().min(8)];
    let ext = if as_json { "json" } else { "md" };
    workspace_root.join(format!("medal-export-{short}.{ext}"))
}

/// 根据可选显式路径解析最终导出文件路径（相对路径解析到工作区根目录，未传则使用默认文件名）。
pub fn resolve_export_path(
    workspace_root: &Path,
    sid: SessionId,
    explicit: Option<&Path>,
    as_json: bool,
) -> PathBuf {
    match explicit {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => workspace_root.join(path),
        None => default_export_path(workspace_root, sid, as_json),
    }
}

/// 创建必要父目录并将导出内容写入磁盘文件。
pub fn write_export_file(path: &Path, content: &str) -> Result<(), AppError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)?;
    Ok(())
}

/// 将活跃分支条目格式化为 Markdown 或 JSON 导出字符串（供 CLI、REPL 与 TUI 共用）。
pub fn render_export_content(
    state: &SessionState,
    branch: &[&SessionEntry],
    as_json: bool,
) -> Result<String, AppError> {
    if as_json {
        return serde_json::to_string_pretty(branch)
            .map_err(|err| AppError::Parse(format!("failed to serialize session export: {err}")));
    }

    let mut md = String::new();
    let title = state.title().unwrap_or("medal session");
    let _ = writeln!(md, "# {title}\n");
    let _ = writeln!(md, "- **Session ID**: `{}`", state.session_id());
    let _ = writeln!(md, "- **Model**: `{}`", state.model().unwrap_or("unknown"));
    if let Some(ws) = state.workspace_root() {
        let _ = writeln!(md, "- **Workspace**: `{ws}`");
    }
    let _ = writeln!(md, "- **Active entries**: {}\n", branch.len());

    for entry in branch {
        match &entry.payload {
            EntryPayload::UserMessage { content } => {
                md.push_str("## User\n\n");
                append_blocks_markdown(&mut md, content);
            }
            EntryPayload::AssistantMessage { content, .. } => {
                md.push_str("## Assistant\n\n");
                append_blocks_markdown(&mut md, content);
            }
            EntryPayload::ToolResults { results, .. } if !results.is_empty() => {
                md.push_str("## Tool Results\n\n");
                append_tool_results_markdown(&mut md, results);
            }
            EntryPayload::CompactionCheckpoint { summary, .. } => {
                md.push_str("## Compaction Checkpoint\n\n");
                md.push_str(summary);
                md.push_str("\n\n");
            }
            EntryPayload::ModelChanged {
                previous,
                current,
                provider,
            }
            | EntryPayload::ModelAndPolicyChanged {
                previous,
                current,
                provider,
                ..
            } => {
                if let Some(pid) = provider {
                    let _ = writeln!(md, "> Model changed: `{previous}` -> `{pid}/{current}`\n");
                } else {
                    let _ = writeln!(md, "> Model changed: `{previous}` -> `{current}`\n");
                }
                if let EntryPayload::ModelAndPolicyChanged {
                    previous_mode,
                    current_mode,
                    ..
                } = &entry.payload
                {
                    let _ = writeln!(
                        md,
                        "> Mode changed: `{previous_mode:?}` -> `{current_mode:?}`\n"
                    );
                }
            }
            EntryPayload::PolicyModeChanged { previous, current } => {
                let _ = writeln!(md, "> Mode changed: `{previous:?}` -> `{current:?}`\n");
            }
            EntryPayload::SessionRenamed { title } => {
                let _ = writeln!(md, "> Session renamed to: `{title}`\n");
            }
            _ => {}
        }
    }
    Ok(md)
}

fn markdown_code_fence(text: &str) -> String {
    let mut max_run = 0usize;
    let mut current_run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            current_run += 1;
            max_run = max_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    "`".repeat(max_run.saturating_add(1).max(3))
}

fn append_blocks_markdown(out: &mut String, blocks: &[ContentBlock]) {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                out.push_str(text);
                out.push_str("\n\n");
            }
            ContentBlock::Thinking { text, .. } if !text.trim().is_empty() => {
                out.push_str("<details><summary>Thinking</summary>\n\n");
                out.push_str(text);
                out.push_str("\n\n</details>\n\n");
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                let _ = writeln!(out, "- Tool call `{name}` (`{id}`): `{input}`\n");
            }
            _ => {}
        }
    }
}

fn append_tool_results_markdown(out: &mut String, results: &[ContentBlock]) {
    for block in results {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        {
            let badge = if *is_error { " [ERROR]" } else { "" };
            let _ = writeln!(out, "### Tool Result `{tool_use_id}`{badge}\n");
            if content.is_empty() {
                out.push_str("_(empty output)_\n\n");
                continue;
            }
            for item in content {
                match item {
                    ToolOutputBlock::Text { text } => {
                        let body = text.trim_end_matches('\n');
                        let fence = markdown_code_fence(body);
                        let _ = writeln!(out, "{fence}text\n{body}\n{fence}\n");
                    }
                    ToolOutputBlock::TruncatedNotice {
                        original_bytes,
                        kept_bytes,
                        spill_path,
                    } => {
                        if let Some(path) = spill_path {
                            let _ = writeln!(
                                out,
                                "> Truncated: kept {kept_bytes} of {original_bytes} bytes (full output: `{path}`)\n"
                            );
                        } else {
                            let _ = writeln!(
                                out,
                                "> Truncated: kept {kept_bytes} of {original_bytes} bytes\n"
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{SessionId, StopReason, TokenUsage, ToolCallId, TurnId};

    use super::*;

    #[test]
    fn render_export_markdown_includes_tool_results_and_truncation_badges() {
        let sid = SessionId::new();
        let e1 = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/tmp/demo".to_owned()),
                thinking: None,
                policy_mode: None,
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            2_000,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("run tests")],
            },
        );
        let turn_id = TurnId::new();
        let call_ok = ToolCallId::new("call_ok").unwrap();
        let call_err = ToolCallId::new("call_err").unwrap();
        let e3 = SessionEntry::new(
            Some(e2.id),
            3_000,
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![ContentBlock::ToolUse {
                    id: call_ok.clone(),
                    name: "shell_exec".to_owned(),
                    input: serde_json::json!({"command": "cargo test"}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let e4 = SessionEntry::new(
            Some(e3.id),
            4_000,
            EntryPayload::ToolResults {
                turn_id,
                results: vec![
                    ContentBlock::ToolResult {
                        tool_use_id: call_ok,
                        content: vec![
                            ToolOutputBlock::text("test result: ok.\n```nested```"),
                            ToolOutputBlock::TruncatedNotice {
                                original_bytes: 50_000,
                                kept_bytes: 32_768,
                                spill_path: Some("/tmp/spill-1.txt".to_owned()),
                            },
                        ],
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        tool_use_id: call_err,
                        content: vec![ToolOutputBlock::text("permission denied")],
                        is_error: true,
                    },
                ],
                delegated_usage: TokenUsage::default(),
            },
        );

        let state = SessionState::from_entries(sid, vec![e1, e2, e3, e4]).unwrap();
        let branch = state.active_branch().unwrap();
        let md = render_export_content(&state, &branch, false).unwrap();

        assert!(
            md.contains("## Tool Results"),
            "missing Tool Results heading:\n{md}"
        );
        assert!(md.contains("### Tool Result `call_ok`\n"), "{md}");
        assert!(md.contains("test result: ok."), "{md}");
        assert!(
            md.contains("````text"),
            "fence should expand past triple backticks:\n{md}"
        );
        assert!(
            md.contains("Truncated: kept 32768 of 50000 bytes (full output: `/tmp/spill-1.txt`)"),
            "{md}"
        );
        assert!(md.contains("### Tool Result `call_err` [ERROR]\n"), "{md}");
        assert!(md.contains("permission denied"), "{md}");
    }
}
