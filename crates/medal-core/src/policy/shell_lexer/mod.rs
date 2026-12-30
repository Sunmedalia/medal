//! POSIX Shell 命令行词法分析器：处理引号、转义、复合连接符与嵌套命令替换。

use std::collections::VecDeque;

use super::shell_policy::MAX_SHELL_EVAL_DEPTH;

mod heredoc;
mod quotes;

use heredoc::{
    HeredocTarget, PendingHeredoc, consume_pending_heredocs, is_ifs_var_expr,
    is_unbraced_ifs_ahead, parse_heredoc_delimiter,
};
use quotes::{
    consume_and_scan_brace_expansion, consume_ansi_c_quote, consume_backtick_inner,
    consume_balanced_parens,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ShellTokenSegment {
    pub(super) words: Vec<String>,
    pub(super) stdin_payloads: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(super) struct ParsedShellCommand {
    pub(super) segments: Vec<ShellTokenSegment>,
    has_control_operators: bool,
    pub(super) has_redirection: bool,
    has_expansion_or_subshell: bool,
    has_quotes: bool,
    has_unclosed_quote: bool,
    has_non_ascii_ws: bool,
    has_comment: bool,
    has_glob_or_tilde: bool,
    pub(super) depth_exceeded: bool,
}

impl ParsedShellCommand {
    pub(super) fn is_single_clean_command(&self) -> bool {
        self.segments.len() == 1
            && !self.segments[0].words.is_empty()
            && !self.has_control_operators
            && !self.has_redirection
            && !self.has_expansion_or_subshell
            && !self.has_unclosed_quote
            && !self.has_non_ascii_ws
            && !self.has_comment
            && !self.has_glob_or_tilde
            && !self.depth_exceeded
    }

    pub(super) fn is_simple_unquoted_literal(&self) -> bool {
        self.is_single_clean_command() && !self.has_quotes
    }
}

#[inline]
fn peek_char(chars: &std::str::Chars<'_>) -> Option<char> {
    chars.clone().next()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NextWordTarget {
    Args,
    DiscardRedir,
    HereString,
}

fn merge_nested_shell(inner: &str, out: &mut ParsedShellCommand, depth: u8) {
    if inner.trim().is_empty() {
        return;
    }
    if depth >= MAX_SHELL_EVAL_DEPTH {
        out.depth_exceeded = true;
        return;
    }
    let sub = tokenize_shell_command_depth(inner, depth + 1);
    if sub.depth_exceeded {
        out.depth_exceeded = true;
    }
    out.segments.extend(sub.segments);
}

/// 零依赖轻量 POSIX Shell 词法切分器：支持单双引号、ANSI-C 引号（`$'...'`）、`$IFS` 分词、
/// 转义与行续接、注释、Heredoc / Here-string 载荷捕获、复合命令/子壳边界、重定向、通配符/波浪号与展开语法。
pub(super) fn tokenize_shell_command(raw: &str) -> ParsedShellCommand {
    tokenize_shell_command_depth(raw, 0)
}

#[allow(clippy::too_many_lines)]
pub(super) fn tokenize_shell_command_depth(raw: &str, depth: u8) -> ParsedShellCommand {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum QuoteState {
        None,
        Single,
        Double,
    }

    let mut out = ParsedShellCommand::default();
    let mut current_words: Vec<String> = Vec::new();
    let mut current_stdin_payloads: Vec<String> = Vec::new();
    let mut current_word = String::new();
    let mut in_word = false;
    let mut word_quoted = false;
    let mut next_word_target = NextWordTarget::Args;
    let mut quote = QuoteState::None;
    let mut pending_heredocs: VecDeque<PendingHeredoc> = VecDeque::new();
    let mut chars = raw.chars();

    let flush_word = |words: &mut Vec<String>,
                      stdin_payloads: &mut Vec<String>,
                      word: &mut String,
                      flag: &mut bool,
                      quoted: &mut bool,
                      target: &mut NextWordTarget| {
        if *flag {
            let taken = std::mem::take(word);
            match *target {
                NextWordTarget::Args => words.push(taken),
                NextWordTarget::DiscardRedir => *target = NextWordTarget::Args,
                NextWordTarget::HereString => {
                    stdin_payloads.push(taken);
                    *target = NextWordTarget::Args;
                }
            }
            *flag = false;
            *quoted = false;
        }
    };
    let flush_segment = |segments: &mut Vec<ShellTokenSegment>,
                         words: &mut Vec<String>,
                         stdin_payloads: &mut Vec<String>,
                         heredocs: &mut VecDeque<PendingHeredoc>| {
        if words.is_empty() {
            stdin_payloads.clear();
            for hd in heredocs.iter_mut() {
                if hd.target == HeredocTarget::CurrentSegment {
                    hd.target = HeredocTarget::Detached;
                }
            }
        } else {
            let seg_idx = segments.len();
            segments.push(ShellTokenSegment {
                words: std::mem::take(words),
                stdin_payloads: std::mem::take(stdin_payloads),
            });
            for hd in heredocs.iter_mut() {
                if hd.target == HeredocTarget::CurrentSegment {
                    hd.target = HeredocTarget::Segment(seg_idx);
                }
            }
        }
    };

    while let Some(ch) = chars.next() {
        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                } else {
                    current_word.push(ch);
                }
            }
            QuoteState::Double => match ch {
                '"' => quote = QuoteState::None,
                '\\' => {
                    if peek_char(&chars) == Some('\n') {
                        let _ = chars.next();
                    } else if peek_char(&chars) == Some('\r') {
                        let _ = chars.next();
                        if peek_char(&chars) == Some('\n') {
                            let _ = chars.next();
                        }
                    } else if let Some(next) = chars.next() {
                        if matches!(next, '$' | '`' | '"' | '\\') {
                            current_word.push(next);
                        } else {
                            current_word.push('\\');
                            current_word.push(next);
                        }
                    }
                }
                '$' => {
                    out.has_expansion_or_subshell = true;
                    if peek_char(&chars) == Some('(') {
                        let _ = chars.next();
                        let inner = consume_balanced_parens(&mut chars);
                        current_word.push_str("$(");
                        current_word.push_str(&inner);
                        current_word.push(')');
                        merge_nested_shell(&inner, &mut out, depth);
                    } else if peek_char(&chars) == Some('{') {
                        let _ = chars.next();
                        let brace_body =
                            consume_and_scan_brace_expansion(&mut chars, true, &mut out, depth);
                        current_word.push_str("${");
                        current_word.push_str(&brace_body);
                        current_word.push('}');
                    } else {
                        current_word.push('$');
                    }
                }
                '`' => {
                    out.has_expansion_or_subshell = true;
                    let inner = consume_backtick_inner(&mut chars, true);
                    current_word.push('`');
                    current_word.push_str(&inner);
                    current_word.push('`');
                    merge_nested_shell(&inner, &mut out, depth);
                }
                _ => current_word.push(ch),
            },
            QuoteState::None => match ch {
                '#' if !in_word => {
                    out.has_comment = true;
                    next_word_target = NextWordTarget::Args;
                    for c in chars.by_ref() {
                        if c == '\n' {
                            flush_segment(
                                &mut out.segments,
                                &mut current_words,
                                &mut current_stdin_payloads,
                                &mut pending_heredocs,
                            );
                            out.has_control_operators = true;
                            consume_pending_heredocs(
                                &mut chars,
                                &mut pending_heredocs,
                                &mut out,
                                depth,
                            );
                            break;
                        }
                    }
                }
                '\'' => {
                    out.has_quotes = true;
                    word_quoted = true;
                    in_word = true;
                    quote = QuoteState::Single;
                }
                '"' => {
                    out.has_quotes = true;
                    word_quoted = true;
                    in_word = true;
                    quote = QuoteState::Double;
                }
                '\\' => {
                    out.has_quotes = true;
                    if peek_char(&chars) == Some('\n') {
                        let _ = chars.next();
                    } else if peek_char(&chars) == Some('\r') {
                        let _ = chars.next();
                        if peek_char(&chars) == Some('\n') {
                            let _ = chars.next();
                        }
                    } else {
                        word_quoted = true;
                        in_word = true;
                        if let Some(next) = chars.next() {
                            current_word.push(next);
                        }
                    }
                }
                ' ' | '\t' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                }
                '\n' | '\r' => {
                    if ch == '\r' && peek_char(&chars) == Some('\n') {
                        let _ = chars.next();
                    }
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_control_operators = true;
                    consume_pending_heredocs(&mut chars, &mut pending_heredocs, &mut out, depth);
                }
                ';' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_control_operators = true;
                }
                '|' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_control_operators = true;
                    if matches!(peek_char(&chars), Some('|' | '&')) {
                        let _ = chars.next();
                    }
                }
                '&' => {
                    if peek_char(&chars) == Some('>') {
                        // Bash `&>` / `&>>` 重定向：留在当前命令段内，不拆分段
                        let _ = chars.next();
                        if peek_char(&chars) == Some('>') {
                            let _ = chars.next();
                        }
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                        out.has_redirection = true;
                        next_word_target = NextWordTarget::DiscardRedir;
                    } else {
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                        flush_segment(
                            &mut out.segments,
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut pending_heredocs,
                        );
                        next_word_target = NextWordTarget::Args;
                        out.has_control_operators = true;
                        if peek_char(&chars) == Some('&') {
                            let _ = chars.next();
                        }
                    }
                }
                '>' | '<' => {
                    if peek_char(&chars) == Some('(') {
                        let _ = chars.next();
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                        flush_segment(
                            &mut out.segments,
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut pending_heredocs,
                        );
                        next_word_target = NextWordTarget::Args;
                        out.has_redirection = true;
                        out.has_expansion_or_subshell = true;
                        let inner = consume_balanced_parens(&mut chars);
                        merge_nested_shell(&inner, &mut out, depth);
                    } else {
                        // 丢弃紧贴重定向符前的数字文件描述符（如 `2>/dev/null` 中的 `2`）
                        if in_word
                            && !word_quoted
                            && !current_word.is_empty()
                            && current_word.bytes().all(|b| b.is_ascii_digit())
                        {
                            current_word.clear();
                            in_word = false;
                        } else {
                            flush_word(
                                &mut current_words,
                                &mut current_stdin_payloads,
                                &mut current_word,
                                &mut in_word,
                                &mut word_quoted,
                                &mut next_word_target,
                            );
                        }
                        out.has_redirection = true;
                        if ch == '<' && peek_char(&chars) == Some('<') {
                            let _ = chars.next();
                            if peek_char(&chars) == Some('<') {
                                // Here-string (`<<<`)：记录其词作为当前段 stdin 载荷
                                let _ = chars.next();
                                next_word_target = NextWordTarget::HereString;
                            } else {
                                // Heredoc (`<<` / `<<-`)：立即解析界定符并在换行后消费正文
                                let strip_tabs = if peek_char(&chars) == Some('-') {
                                    let _ = chars.next();
                                    true
                                } else {
                                    false
                                };
                                if let Some((delimiter, quoted)) =
                                    parse_heredoc_delimiter(&mut chars)
                                {
                                    pending_heredocs.push_back(PendingHeredoc {
                                        delimiter,
                                        strip_tabs,
                                        quoted,
                                        target: HeredocTarget::CurrentSegment,
                                    });
                                }
                            }
                        } else {
                            if matches!(peek_char(&chars), Some('&' | '|' | '>'))
                                || peek_char(&chars) == Some(ch)
                            {
                                let _ = chars.next();
                            }
                            next_word_target = NextWordTarget::DiscardRedir;
                        }
                    }
                }
                '`' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_expansion_or_subshell = true;
                    let inner = consume_backtick_inner(&mut chars, false);
                    merge_nested_shell(&inner, &mut out, depth);
                }
                '(' | ')' => {
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                    flush_segment(
                        &mut out.segments,
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut pending_heredocs,
                    );
                    next_word_target = NextWordTarget::Args;
                    out.has_expansion_or_subshell = true;
                }
                '{' | '}' => {
                    out.has_expansion_or_subshell = true;
                    let is_standalone_group_delim = !in_word
                        && peek_char(&chars).is_none_or(|next| {
                            next.is_whitespace() || matches!(next, ';' | '|' | '&' | ')')
                        });
                    if is_standalone_group_delim {
                        flush_segment(
                            &mut out.segments,
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut pending_heredocs,
                        );
                        next_word_target = NextWordTarget::Args;
                    } else {
                        in_word = true;
                        current_word.push(ch);
                    }
                }
                '$' => {
                    out.has_expansion_or_subshell = true;
                    if peek_char(&chars) == Some('\'') {
                        // ANSI-C 引号 `$'...'`：解码转义序列并拼入当前词（捕获 `rm -rf $'/'` 与 `r$''m -rf /`）
                        let _ = chars.next();
                        out.has_quotes = true;
                        word_quoted = true;
                        in_word = true;
                        if !consume_ansi_c_quote(&mut chars, &mut current_word) {
                            out.has_unclosed_quote = true;
                        }
                    } else if peek_char(&chars) == Some('"') {
                        let _ = chars.next();
                        out.has_quotes = true;
                        word_quoted = true;
                        in_word = true;
                        quote = QuoteState::Double;
                    } else if peek_char(&chars) == Some('(') {
                        let _ = chars.next();
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                        flush_segment(
                            &mut out.segments,
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut pending_heredocs,
                        );
                        next_word_target = NextWordTarget::Args;
                        let inner = consume_balanced_parens(&mut chars);
                        merge_nested_shell(&inner, &mut out, depth);
                    } else if peek_char(&chars) == Some('{') {
                        let _ = chars.next();
                        let brace_body =
                            consume_and_scan_brace_expansion(&mut chars, false, &mut out, depth);
                        if is_ifs_var_expr(&brace_body) {
                            flush_word(
                                &mut current_words,
                                &mut current_stdin_payloads,
                                &mut current_word,
                                &mut in_word,
                                &mut word_quoted,
                                &mut next_word_target,
                            );
                        } else {
                            in_word = true;
                            current_word.push_str("${");
                            current_word.push_str(&brace_body);
                            current_word.push('}');
                        }
                    } else if is_unbraced_ifs_ahead(chars.as_str()) {
                        let _ = chars.next();
                        let _ = chars.next();
                        let _ = chars.next();
                        flush_word(
                            &mut current_words,
                            &mut current_stdin_payloads,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut next_word_target,
                        );
                    } else {
                        in_word = true;
                        current_word.push('$');
                    }
                }
                '*' | '?' | '[' | ']' => {
                    out.has_glob_or_tilde = true;
                    in_word = true;
                    current_word.push(ch);
                }
                '~' => {
                    if !in_word || current_word.ends_with('=') {
                        out.has_glob_or_tilde = true;
                    }
                    in_word = true;
                    current_word.push('~');
                }
                c if c.is_whitespace() => {
                    out.has_non_ascii_ws = true;
                    flush_word(
                        &mut current_words,
                        &mut current_stdin_payloads,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut next_word_target,
                    );
                }
                c => {
                    in_word = true;
                    current_word.push(c);
                }
            },
        }
    }

    if quote != QuoteState::None {
        out.has_unclosed_quote = true;
    }
    flush_word(
        &mut current_words,
        &mut current_stdin_payloads,
        &mut current_word,
        &mut in_word,
        &mut word_quoted,
        &mut next_word_target,
    );
    flush_segment(
        &mut out.segments,
        &mut current_words,
        &mut current_stdin_payloads,
        &mut pending_heredocs,
    );
    out
}
