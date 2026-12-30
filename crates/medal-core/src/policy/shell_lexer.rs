//! POSIX Shell 命令行词法分析器：处理引号、转义、复合连接符与嵌套命令替换。

use std::collections::VecDeque;

use super::shell_policy::MAX_SHELL_EVAL_DEPTH;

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
enum HeredocTarget {
    CurrentSegment,
    Segment(usize),
    Detached,
}

struct PendingHeredoc {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
    target: HeredocTarget,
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

#[allow(clippy::too_many_lines)]
fn consume_and_scan_brace_expansion(
    chars: &mut std::str::Chars<'_>,
    in_double_quotes: bool,
    out: &mut ParsedShellCommand,
    depth: u8,
) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BraceQuote {
        None,
        Single,
        Double,
        AnsiC,
    }

    let mut body = String::new();
    let mut quote = BraceQuote::None;

    while let Some(c) = chars.next() {
        match quote {
            BraceQuote::Single => {
                body.push(c);
                if c == '\'' {
                    quote = BraceQuote::None;
                }
            }
            BraceQuote::AnsiC => {
                body.push(c);
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        body.push(next);
                    }
                } else if c == '\'' {
                    quote = BraceQuote::None;
                }
            }
            BraceQuote::Double => match c {
                '\\' => {
                    body.push(c);
                    if let Some(next) = chars.next() {
                        body.push(next);
                    }
                }
                '"' => {
                    body.push(c);
                    quote = BraceQuote::None;
                }
                '$' if peek_char(chars) == Some('(') => {
                    let _ = chars.next();
                    let inner = consume_balanced_parens(chars);
                    body.push_str("$(");
                    body.push_str(&inner);
                    body.push(')');
                    merge_nested_shell(&inner, out, depth);
                }
                '$' if peek_char(chars) == Some('{') => {
                    let _ = chars.next();
                    let nested = if depth >= MAX_SHELL_EVAL_DEPTH {
                        out.depth_exceeded = true;
                        String::new()
                    } else {
                        consume_and_scan_brace_expansion(chars, true, out, depth + 1)
                    };
                    body.push_str("${");
                    body.push_str(&nested);
                    body.push('}');
                }
                '`' => {
                    let inner = consume_backtick_inner(chars, true);
                    body.push('`');
                    body.push_str(&inner);
                    body.push('`');
                    merge_nested_shell(&inner, out, depth);
                }
                _ => body.push(c),
            },
            BraceQuote::None => match c {
                '}' => break,
                '\\' => {
                    body.push(c);
                    if let Some(next) = chars.next() {
                        body.push(next);
                    }
                }
                '\'' if !in_double_quotes => {
                    body.push(c);
                    quote = BraceQuote::Single;
                }
                '"' => {
                    body.push(c);
                    quote = BraceQuote::Double;
                }
                '$' if !in_double_quotes && peek_char(chars) == Some('\'') => {
                    let _ = chars.next();
                    body.push_str("$'");
                    quote = BraceQuote::AnsiC;
                }
                '$' if peek_char(chars) == Some('(') => {
                    let _ = chars.next();
                    let inner = consume_balanced_parens(chars);
                    body.push_str("$(");
                    body.push_str(&inner);
                    body.push(')');
                    merge_nested_shell(&inner, out, depth);
                }
                '$' if peek_char(chars) == Some('{') => {
                    let _ = chars.next();
                    let nested = if depth >= MAX_SHELL_EVAL_DEPTH {
                        out.depth_exceeded = true;
                        String::new()
                    } else {
                        consume_and_scan_brace_expansion(chars, in_double_quotes, out, depth + 1)
                    };
                    body.push_str("${");
                    body.push_str(&nested);
                    body.push('}');
                }
                '`' => {
                    let inner = consume_backtick_inner(chars, in_double_quotes);
                    body.push('`');
                    body.push_str(&inner);
                    body.push('`');
                    merge_nested_shell(&inner, out, depth);
                }
                _ => body.push(c),
            },
        }
    }
    body
}

fn is_unbraced_ifs_ahead(rest: &str) -> bool {
    rest.strip_prefix("IFS").is_some_and(|after| {
        after
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
    })
}

fn is_ifs_var_expr(expr: &str) -> bool {
    expr == "IFS"
        || expr.strip_prefix("IFS").is_some_and(|after| {
            after
                .chars()
                .next()
                .is_some_and(|c| matches!(c, ':' | '-' | '+' | '=' | '?' | '#' | '%' | '/'))
        })
}

fn parse_heredoc_delimiter(chars: &mut std::str::Chars<'_>) -> Option<(String, bool)> {
    while matches!(peek_char(chars), Some(' ' | '\t')) {
        let _ = chars.next();
    }
    let mut delim = String::new();
    let mut quoted = false;
    while let Some(c) = peek_char(chars) {
        if matches!(
            c,
            ' ' | '\t' | '\n' | '\r' | ';' | '|' | '&' | '<' | '>' | '(' | ')'
        ) {
            break;
        }
        let _ = chars.next();
        match c {
            '\'' => {
                quoted = true;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    delim.push(inner);
                }
            }
            '"' => {
                quoted = true;
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        break;
                    }
                    if inner == '\\'
                        && let Some(escaped) = chars.next()
                    {
                        delim.push(escaped);
                    } else {
                        delim.push(inner);
                    }
                }
            }
            '\\' => {
                quoted = true;
                if let Some(escaped) = chars.next() {
                    delim.push(escaped);
                }
            }
            other => delim.push(other),
        }
    }
    (!delim.is_empty()).then_some((delim, quoted))
}

fn consume_pending_heredocs(
    chars: &mut std::str::Chars<'_>,
    pending: &mut VecDeque<PendingHeredoc>,
    out: &mut ParsedShellCommand,
    depth: u8,
) {
    while let Some(hd) = pending.pop_front() {
        let mut body = String::new();
        loop {
            let mut line = String::new();
            let mut any_char = false;
            for c in chars.by_ref() {
                any_char = true;
                if c == '\n' {
                    break;
                }
                line.push(c);
            }
            if !any_char {
                break;
            }
            if line.ends_with('\r') {
                line.pop();
            }
            let effective_line = if hd.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if effective_line == hd.delimiter {
                break;
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(effective_line);
        }

        if !body.is_empty() {
            if let HeredocTarget::Segment(seg_idx) = hd.target
                && let Some(seg) = out.segments.get_mut(seg_idx)
            {
                seg.stdin_payloads.push(body.clone());
            }
            // 非引号界定的 heredoc 正文会跨多行求值 `$(...)` 与反引号命令替换
            if !hd.quoted {
                scan_unquoted_heredoc_substitutions(&body, out, depth);
            }
        }
    }
}

fn scan_unquoted_heredoc_substitutions(body: &str, out: &mut ParsedShellCommand, depth: u8) {
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let _ = chars.next();
            }
            '$' if peek_char(&chars) == Some('(') => {
                let _ = chars.next();
                out.has_expansion_or_subshell = true;
                let inner = consume_balanced_parens(&mut chars);
                merge_nested_shell(&inner, out, depth);
            }
            '`' => {
                out.has_expansion_or_subshell = true;
                let inner = consume_backtick_inner(&mut chars, false);
                merge_nested_shell(&inner, out, depth);
            }
            _ => {}
        }
    }
}

fn consume_ansi_c_quote(chars: &mut std::str::Chars<'_>, out_word: &mut String) -> bool {
    while let Some(c) = chars.next() {
        if c == '\'' {
            return true;
        }
        if c != '\\' {
            out_word.push(c);
            continue;
        }
        let Some(esc) = chars.next() else {
            return false;
        };
        match esc {
            '\\' => out_word.push('\\'),
            '\'' => out_word.push('\''),
            '"' => out_word.push('"'),
            'a' => out_word.push('\x07'),
            'b' => out_word.push('\x08'),
            'e' | 'E' => out_word.push('\x1b'),
            'f' => out_word.push('\x0c'),
            'n' => out_word.push('\n'),
            'r' => out_word.push('\r'),
            't' => out_word.push('\t'),
            'v' => out_word.push('\x0b'),
            '?' => out_word.push('?'),
            'x' => {
                if let Some(val) = consume_hex_digits(chars, 2)
                    && let Ok(byte) = u8::try_from(val)
                {
                    out_word.push(char::from(byte));
                }
            }
            'u' => {
                if let Some(val) = consume_hex_digits(chars, 4)
                    && let Some(decoded) = char::from_u32(val)
                {
                    out_word.push(decoded);
                }
            }
            'U' => {
                if let Some(val) = consume_hex_digits(chars, 8)
                    && let Some(decoded) = char::from_u32(val)
                {
                    out_word.push(decoded);
                }
            }
            'c' => {
                if let Some(ctrl) = chars.next()
                    && ctrl.is_ascii()
                {
                    let byte = (ctrl.to_ascii_uppercase() as u8) ^ 0x40;
                    out_word.push(char::from(byte));
                }
            }
            d @ '0'..='7' => {
                let mut val = u32::from(d as u8 - b'0');
                for _ in 0..2 {
                    if let Some(next_d @ '0'..='7') = peek_char(chars) {
                        let _ = chars.next();
                        val = (val << 3) | u32::from(next_d as u8 - b'0');
                    } else {
                        break;
                    }
                }
                if let Ok(byte) = u8::try_from(val & 0xFF) {
                    out_word.push(char::from(byte));
                }
            }
            other => {
                out_word.push('\\');
                out_word.push(other);
            }
        }
    }
    false
}

fn consume_hex_digits(chars: &mut std::str::Chars<'_>, max_digits: usize) -> Option<u32> {
    let mut val = 0u32;
    let mut count = 0usize;
    while count < max_digits {
        let Some(digit) = peek_char(chars).and_then(|c| c.to_digit(16)) else {
            break;
        };
        let _ = chars.next();
        val = (val << 4) | digit;
        count += 1;
    }
    (count > 0).then_some(val)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseFrameState {
    AfterCase,
    ExpectIn,
    InPattern,
    InBody,
}

struct CaseFrame {
    paren_depth: usize,
    state: CaseFrameState,
}

fn finish_case_word(
    in_word: &mut bool,
    word: &mut String,
    quoted: &mut bool,
    expect_cmd: &mut bool,
    case_stack: &mut Vec<CaseFrame>,
    depth: usize,
) {
    if !*in_word {
        *quoted = false;
        word.clear();
        return;
    }
    *in_word = false;
    let w = std::mem::take(word);
    let was_quoted = std::mem::replace(quoted, false);

    if let Some(top) = case_stack.last_mut()
        && top.paren_depth == depth
    {
        match top.state {
            CaseFrameState::AfterCase => {
                top.state = CaseFrameState::ExpectIn;
                *expect_cmd = false;
                return;
            }
            CaseFrameState::ExpectIn => {
                if !was_quoted && w == "in" {
                    top.state = CaseFrameState::InPattern;
                } else {
                    case_stack.pop();
                }
                *expect_cmd = false;
                return;
            }
            CaseFrameState::InPattern => {
                if !was_quoted && w == "esac" {
                    case_stack.pop();
                    *expect_cmd = false;
                }
                return;
            }
            CaseFrameState::InBody => {
                if !was_quoted && *expect_cmd && w == "esac" {
                    case_stack.pop();
                    *expect_cmd = false;
                    return;
                }
            }
        }
    }

    if !was_quoted && *expect_cmd {
        if w == "case" {
            case_stack.push(CaseFrame {
                paren_depth: depth,
                state: CaseFrameState::AfterCase,
            });
            *expect_cmd = false;
            return;
        }
        if matches!(
            w.as_str(),
            "if" | "then" | "elif" | "else" | "do" | "while" | "until" | "!" | "{"
        ) {
            *expect_cmd = true;
            return;
        }
    }
    *expect_cmd = false;
}

#[allow(clippy::too_many_lines)]
fn consume_balanced_parens(chars: &mut std::str::Chars<'_>) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ParenQuote {
        None,
        Single,
        Double,
        AnsiC,
    }

    let mut inner = String::new();
    let mut depth = 1usize;
    let mut quote = ParenQuote::None;
    let mut at_word_start = true;
    let mut expect_cmd = true;
    let mut in_word = false;
    let mut word_quoted = false;
    let mut current_word = String::new();
    let mut case_stack: Vec<CaseFrame> = Vec::new();

    while let Some(c) = chars.next() {
        match quote {
            ParenQuote::Single => {
                inner.push(c);
                if c == '\'' {
                    quote = ParenQuote::None;
                }
            }
            ParenQuote::AnsiC => {
                inner.push(c);
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        inner.push(next);
                    }
                } else if c == '\'' {
                    quote = ParenQuote::None;
                }
            }
            ParenQuote::Double => match c {
                '\\' => {
                    inner.push(c);
                    if let Some(next) = chars.next() {
                        inner.push(next);
                    }
                }
                '"' => {
                    inner.push(c);
                    quote = ParenQuote::None;
                }
                '$' if peek_char(chars) == Some('(') => {
                    let _ = chars.next();
                    let nested = consume_balanced_parens(chars);
                    inner.push_str("$(");
                    inner.push_str(&nested);
                    inner.push(')');
                }
                '`' => {
                    let nested = consume_backtick_inner(chars, true);
                    inner.push('`');
                    inner.push_str(&nested);
                    inner.push('`');
                }
                _ => inner.push(c),
            },
            ParenQuote::None => match c {
                '\\' => {
                    inner.push(c);
                    if let Some(next) = chars.next() {
                        inner.push(next);
                        current_word.push(next);
                    }
                    in_word = true;
                    word_quoted = true;
                    at_word_start = false;
                }
                '\'' => {
                    inner.push(c);
                    quote = ParenQuote::Single;
                    in_word = true;
                    word_quoted = true;
                    at_word_start = false;
                }
                '"' => {
                    inner.push(c);
                    quote = ParenQuote::Double;
                    in_word = true;
                    word_quoted = true;
                    at_word_start = false;
                }
                '$' if peek_char(chars) == Some('\'') => {
                    let _ = chars.next();
                    inner.push_str("$'");
                    quote = ParenQuote::AnsiC;
                    in_word = true;
                    word_quoted = true;
                    at_word_start = false;
                }
                '#' if at_word_start => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(c);
                    for comment_ch in chars.by_ref() {
                        inner.push(comment_ch);
                        if comment_ch == '\n' {
                            expect_cmd = true;
                            break;
                        }
                    }
                    at_word_start = true;
                }
                '(' => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(c);
                    let in_case_pattern = case_stack.last().is_some_and(|top| {
                        top.paren_depth == depth && top.state == CaseFrameState::InPattern
                    });
                    if !in_case_pattern {
                        depth += 1;
                        expect_cmd = true;
                    }
                    at_word_start = true;
                }
                ')' => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    if let Some(top) = case_stack.last_mut()
                        && top.paren_depth == depth
                        && top.state == CaseFrameState::InPattern
                    {
                        // `case` 模式分支结束符 `)`，不递减外层 `$(...)` 括号深度
                        inner.push(c);
                        top.state = CaseFrameState::InBody;
                        expect_cmd = true;
                        at_word_start = true;
                        continue;
                    }
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    inner.push(c);
                    at_word_start = false;
                    expect_cmd = false;
                }
                ';' => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(c);
                    let mut is_case_term = false;
                    if peek_char(chars) == Some(';') {
                        let _ = chars.next();
                        inner.push(';');
                        is_case_term = true;
                        if peek_char(chars) == Some('&') {
                            let _ = chars.next();
                            inner.push('&');
                        }
                    } else if peek_char(chars) == Some('&') {
                        let _ = chars.next();
                        inner.push('&');
                        is_case_term = true;
                    }
                    if is_case_term
                        && let Some(top) = case_stack.last_mut()
                        && top.paren_depth == depth
                        && top.state == CaseFrameState::InBody
                    {
                        top.state = CaseFrameState::InPattern;
                    }
                    at_word_start = true;
                    expect_cmd = true;
                }
                '|' | '&' | '\n' => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(c);
                    at_word_start = true;
                    expect_cmd = true;
                }
                w if w.is_whitespace() => {
                    finish_case_word(
                        &mut in_word,
                        &mut current_word,
                        &mut word_quoted,
                        &mut expect_cmd,
                        &mut case_stack,
                        depth,
                    );
                    inner.push(w);
                    at_word_start = true;
                }
                _ => {
                    inner.push(c);
                    in_word = true;
                    current_word.push(c);
                    at_word_start = false;
                }
            },
        }
    }
    inner
}

fn consume_backtick_inner(chars: &mut std::str::Chars<'_>, in_double_quotes: bool) -> String {
    let mut inner = String::new();
    while let Some(c) = chars.next() {
        if c == '`' {
            break;
        }
        if c == '\\'
            && let Some(next) = chars.next()
        {
            if matches!(next, '$' | '`' | '\\') || (in_double_quotes && next == '"') {
                inner.push(next);
            } else {
                inner.push('\\');
                inner.push(next);
            }
            continue;
        }
        inner.push(c);
    }
    inner
}
