//! 异步会话标题生成（对标 Codex CLI / Claude Code）：
//!
//! 在会话收到首条用户消息时，在后台以轻量请求（关闭工具与思考、`max_tokens = 64`、15 秒超时）
//! 调用当前模型生成简短、贴合用户语言的会话标题，并通过 `ActorMessage::AutoRename` 安全回传。
//! 标题生成严格遵循尽力而为原则：任何网络或解析异常均静默忽略，绝不干扰主回合执行，
//! 且绝不覆盖用户显式执行 `/rename` 设置的标题。

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use medal_protocol::{CacheTtl, ContentBlock, Message, ThinkingConfig};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::ports::{ModelProvider, ModelRequest, ModelStreamEvent};

use super::handle::ActorMessage;

const TITLE_TIMEOUT: Duration = Duration::from_secs(15);
const TITLE_INPUT_MAX_CHARS: usize = 1000;
const TITLE_OUTPUT_MAX_CHARS: usize = 48;

const AUTO_TITLE_SYSTEM_PROMPT: &str = "\
Generate a concise, descriptive title for a coding assistant session based on the user's first message.\n\
Rules:\n\
- Match the user's language (use Chinese if the user wrote Chinese; English if English).\n\
- Keep it brief: 3 to 6 words in English, or 6 to 16 characters in Chinese.\n\
- Output ONLY the plain title text: no quotes, no markdown, no prefixes like \"Title:\", no trailing punctuation.\n\
- Summarize the core task or intent instead of copying the prompt verbatim.";

/// 从首轮用户输入内容块提取用于标题总结的纯文本种子（空则返回 `None`）。
pub(super) fn extract_title_seed(blocks: &[ContentBlock]) -> Option<String> {
    let mut parts = Vec::new();
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join("\n");
    Some(truncate_chars(&joined, TITLE_INPUT_MAX_CHARS))
}

/// 在后台异步生成会话标题并通过弱引用命令通道回传给 `SessionActor`。
pub(super) fn spawn_auto_title_task(
    provider: Arc<dyn ModelProvider>,
    model: String,
    seed_prompt: String,
    cmd_tx: mpsc::WeakSender<ActorMessage>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let fut = generate_title(provider, model, seed_prompt);
        let generated = tokio::select! {
            () = cancel.cancelled() => return,
            res = tokio::time::timeout(TITLE_TIMEOUT, fut) => res.ok().flatten(),
        };
        let Some(title) = generated else {
            return;
        };
        if cancel.is_cancelled() {
            return;
        }
        if let Some(tx) = cmd_tx.upgrade() {
            tokio::select! {
                () = cancel.cancelled() => {}
                _ = tx.send(ActorMessage::AutoRename { title }) => {}
            }
        }
    });
}

async fn generate_title(
    provider: Arc<dyn ModelProvider>,
    model: String,
    seed_prompt: String,
) -> Option<String> {
    let wrapped_seed = format!("<user_message>\n{seed_prompt}\n</user_message>");
    let req = ModelRequest {
        model,
        system_prompt: AUTO_TITLE_SYSTEM_PROMPT.to_owned(),
        messages: vec![Message::user_text(wrapped_seed)],
        tools: Vec::new(),
        max_tokens: 64,
        temperature: None,
        thinking: ThinkingConfig::disabled(),
        enable_prompt_cache: false,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };

    let mut stream = provider.stream(req).await.ok()?;
    let mut raw = String::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(ModelStreamEvent::TextDelta(delta)) => {
                raw.push_str(&delta);
                if raw.chars().count() >= TITLE_OUTPUT_MAX_CHARS.saturating_mul(4) {
                    break;
                }
            }
            Ok(ModelStreamEvent::Done { .. }) => break,
            Err(_) => return None,
            Ok(_) => {}
        }
    }
    sanitize_generated_title(&raw)
}

/// 清洗模型返回的会话标题（剥离 ANSI/控制/双向覆盖字符、取首个非空行、去 Markdown/引号/常见前缀与尾标点，按字符安全截断）。
pub(crate) fn sanitize_generated_title(raw: &str) -> Option<String> {
    let cleaned_raw = strip_terminal_and_bidi_controls(raw);
    let first_line = cleaned_raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut s = first_line;

    loop {
        let before = s;
        s = s.trim();
        s = s.trim_start_matches('#').trim();
        if let Some(rest) = s
            .strip_prefix("- ")
            .or_else(|| s.strip_prefix("* "))
            .or_else(|| s.strip_prefix("• "))
        {
            s = rest.trim();
        }
        for prefix in [
            "session title:",
            "session title：",
            "title:",
            "title：",
            "会话标题:",
            "会话标题：",
            "标题:",
            "标题：",
        ] {
            if s.len() >= prefix.len()
                && s.is_char_boundary(prefix.len())
                && s[..prefix.len()].eq_ignore_ascii_case(prefix)
            {
                s = s[prefix.len()..].trim();
            }
        }
        s = strip_matching_wrappers(s);
        if s == before {
            break;
        }
    }

    s = s
        .trim_end_matches(['.', '。', '!', '！', ':', '：', ';', '；'])
        .trim();
    s = strip_matching_wrappers(s);

    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_chars(&collapsed, TITLE_OUTPUT_MAX_CHARS))
}

fn strip_matching_wrappers(mut s: &str) -> &str {
    loop {
        let before = s;
        for (open, close) in [
            ("**", "**"),
            ("__", "__"),
            ("`", "`"),
            ("\"", "\""),
            ("'", "'"),
            ("“", "”"),
            ("‘", "’"),
            ("「", "」"),
            ("『", "』"),
            ("《", "》"),
            ("【", "】"),
        ] {
            if let Some(inner) = s.strip_prefix(open).and_then(|t| t.strip_suffix(close)) {
                s = inner.trim();
            }
        }
        if s == before {
            break;
        }
    }
    s
}

fn strip_terminal_and_bidi_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ ... final_byte (0x40..=0x7E)
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL or ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // 其他双字节 ESC 序列
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if matches!(
            ch,
            '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t') {
            continue;
        }
        out.push(ch);
    }
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    while out.ends_with(char::is_whitespace) {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_generated_title_strips_markdown_quotes_prefixes_and_truncates() {
        assert_eq!(
            sanitize_generated_title("Title: \"优化沙箱与 YOLO 权限模式。\"\n\nExtra line"),
            Some("优化沙箱与 YOLO 权限模式".to_owned())
        );
        assert_eq!(
            sanitize_generated_title("## **Fix Seatbelt Proxy Port Locking**!"),
            Some("Fix Seatbelt Proxy Port Locking".to_owned())
        );
        assert_eq!(
            sanitize_generated_title("会话标题：《实现延迟会话持久化》"),
            Some("实现延迟会话持久化".to_owned())
        );
        assert_eq!(sanitize_generated_title("   \n  \"\"  "), None);
        assert_eq!(
            sanitize_generated_title("\x1b[31mFix\x1b[0m \u{202E}Sandbox\x07"),
            Some("Fix Sandbox".to_owned())
        );

        let long = "a".repeat(80);
        let cleaned = sanitize_generated_title(&long).unwrap();
        assert_eq!(cleaned.chars().count(), TITLE_OUTPUT_MAX_CHARS);
    }

    #[test]
    fn extract_title_seed_joins_text_blocks_and_skips_empty() {
        assert_eq!(extract_title_seed(&[]), None);
        assert_eq!(extract_title_seed(&[ContentBlock::text("   \n  ")]), None);
        assert_eq!(
            extract_title_seed(&[
                ContentBlock::text("  first line  "),
                ContentBlock::text("second line")
            ]),
            Some("first line\nsecond line".to_owned())
        );
    }
}
