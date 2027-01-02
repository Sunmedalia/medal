//! 终端用户输入解析、`@path` 工作区文件引用展开与 `!cmd` 本地 Shell 快捷执行。
//!
//! # 安全边界
//! - 所有 `@file` / `@dir` 候选路径必须经过 [`medal_sandbox::WorkspacePathGuard`] 校验，
//!   彻底阻断 `../` 越界与软链接逃逸读取；
//! - 严格区分行首/空白后的 `@path` 与普通邮箱 `user@example.com` 或 Rust 属性；
//! - 限制单文件 64 KiB、单次展开总量 256 KiB 与目录最多 200 条目，跳过二进制文件。

mod shell;

#[cfg(test)]
mod tests;

pub use medal_bootstrap::attachments::{
    AttachedItem, ExpandedPrompt, expand_at_mentions, extract_at_tokens,
};
pub use shell::{run_local_shell, run_local_shell_captured, run_local_shell_captured_with_cancel};

/// 对单行或整段用户终端输入的分类解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedInput {
    /// 以 `/` 开头的斜杠命令（`name` 已去掉前导 `/` 并小写规范化）。
    Slash {
        /// 规范化后的命令名（例如 `"model"`、`"git:commit"`）。
        name: String,
        /// 紧随命令名之后的原始参数串（已去除首尾空白）。
        args: String,
    },
    /// 以 `!` 开头的本地 Shell 逃逸指令（在本地执行，不送入 LLM 上下文）。
    ShellEscape {
        /// 去掉前导 `!` 后的待执行命令串。
        command: String,
    },
    /// 发送给智能体推理的普通文本提示。
    Prompt {
        /// 保留多行缩进但已去除首尾空白的原始提示文本。
        raw: String,
    },
}

/// 将用户原始输入分类为斜杠命令、本地 Shell 快捷执行或模型对话提示。
pub fn parse_user_input(raw: &str) -> ParsedInput {
    let trimmed = raw.trim();
    if let Some(after_slash) = trimmed.strip_prefix('/') {
        let mut parts = after_slash.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let args = parts
            .next()
            .map_or_else(String::new, |s| s.trim().to_owned());
        return ParsedInput::Slash { name, args };
    }
    if let Some(cmd) = trimmed.strip_prefix('!') {
        return ParsedInput::ShellEscape {
            command: cmd.trim().to_owned(),
        };
    }
    ParsedInput::Prompt {
        raw: trimmed.to_owned(),
    }
}
