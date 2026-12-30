//! POSIX Shell 命令行词法分析器：处理引号、转义、复合连接符与嵌套命令替换。

use super::shell_policy::MAX_SHELL_EVAL_DEPTH;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ShellTokenSegment {
    pub(super) words: Vec<String>,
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
    }

    pub(super) fn is_simple_unquoted_literal(&self) -> bool {
        self.is_single_clean_command() && !self.has_quotes
    }
}

/// 零依赖轻量 POSIX Shell 词法切分器：识别单双引号、转义与行续接、注释、复合命令/子壳边界、
/// 重定向（跳过目标词并剔除 fd 数字）、通配符/波浪号与展开语法。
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
    let mut current_word = String::new();
    let mut in_word = false;
    let mut word_quoted = false;
    let mut skip_next_word = false;
    let mut quote = QuoteState::None;
    let mut chars = raw.chars().peekable();

    let flush_word = |words: &mut Vec<String>,
                      word: &mut String,
                      flag: &mut bool,
                      quoted: &mut bool,
                      skip: &mut bool| {
        if *flag {
            let taken = std::mem::take(word);
            if *skip {
                *skip = false;
            } else {
                words.push(taken);
            }
            *flag = false;
            *quoted = false;
        }
    };
    let flush_segment = |segments: &mut Vec<ShellTokenSegment>, words: &mut Vec<String>| {
        if !words.is_empty() {
            segments.push(ShellTokenSegment {
                words: std::mem::take(words),
            });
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
                    if chars.peek() == Some(&'\n') {
                        let _ = chars.next();
                    } else if chars.peek() == Some(&'\r') {
                        let _ = chars.next();
                        if chars.peek() == Some(&'\n') {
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
                    if chars.peek() == Some(&'(') {
                        let _ = chars.next();
                        let inner = consume_balanced_parens(&mut chars);
                        current_word.push_str("$(");
                        current_word.push_str(&inner);
                        current_word.push(')');
                        if depth < MAX_SHELL_EVAL_DEPTH && !inner.trim().is_empty() {
                            out.segments
                                .extend(tokenize_shell_command_depth(&inner, depth + 1).segments);
                        }
                    } else {
                        current_word.push('$');
                    }
                }
                '`' => {
                    out.has_expansion_or_subshell = true;
                    let inner = consume_backtick_inner(&mut chars);
                    current_word.push('`');
                    current_word.push_str(&inner);
                    current_word.push('`');
                    if depth < MAX_SHELL_EVAL_DEPTH && !inner.trim().is_empty() {
                        out.segments
                            .extend(tokenize_shell_command_depth(&inner, depth + 1).segments);
                    }
                }
                _ => current_word.push(ch),
            },
            QuoteState::None => match ch {
                '#' if !in_word => {
                    out.has_comment = true;
                    skip_next_word = false;
                    for c in chars.by_ref() {
                        if c == '\n' {
                            flush_segment(&mut out.segments, &mut current_words);
                            out.has_control_operators = true;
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
                    if chars.peek() == Some(&'\n') {
                        let _ = chars.next();
                    } else if chars.peek() == Some(&'\r') {
                        let _ = chars.next();
                        if chars.peek() == Some(&'\n') {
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
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut skip_next_word,
                    );
                }
                '\n' | '\r' | ';' => {
                    flush_word(
                        &mut current_words,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut skip_next_word,
                    );
                    flush_segment(&mut out.segments, &mut current_words);
                    skip_next_word = false;
                    out.has_control_operators = true;
                }
                '|' | '&' => {
                    flush_word(
                        &mut current_words,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut skip_next_word,
                    );
                    flush_segment(&mut out.segments, &mut current_words);
                    skip_next_word = false;
                    out.has_control_operators = true;
                    if chars.peek() == Some(&ch) {
                        let _ = chars.next();
                    }
                }
                '>' | '<' => {
                    if chars.peek() == Some(&'(') {
                        let _ = chars.next();
                        flush_word(
                            &mut current_words,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut skip_next_word,
                        );
                        flush_segment(&mut out.segments, &mut current_words);
                        skip_next_word = false;
                        out.has_redirection = true;
                        out.has_expansion_or_subshell = true;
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
                                &mut current_word,
                                &mut in_word,
                                &mut word_quoted,
                                &mut skip_next_word,
                            );
                        }
                        out.has_redirection = true;
                        if ch == '<' && chars.peek() == Some(&'<') {
                            let _ = chars.next();
                            if matches!(chars.peek(), Some(&'<' | &'-')) {
                                let _ = chars.next();
                            }
                        } else if matches!(chars.peek(), Some(&'&' | &'|' | &'>'))
                            || chars.peek() == Some(&ch)
                        {
                            let _ = chars.next();
                        }
                        skip_next_word = true;
                    }
                }
                '(' | ')' | '{' | '}' | '`' => {
                    flush_word(
                        &mut current_words,
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut skip_next_word,
                    );
                    flush_segment(&mut out.segments, &mut current_words);
                    skip_next_word = false;
                    out.has_expansion_or_subshell = true;
                }
                '$' => {
                    out.has_expansion_or_subshell = true;
                    if chars.peek() == Some(&'(') {
                        let _ = chars.next();
                        flush_word(
                            &mut current_words,
                            &mut current_word,
                            &mut in_word,
                            &mut word_quoted,
                            &mut skip_next_word,
                        );
                        flush_segment(&mut out.segments, &mut current_words);
                        skip_next_word = false;
                    } else if chars.peek() == Some(&'{') {
                        let _ = chars.next();
                        in_word = true;
                        current_word.push_str("${");
                        for inner_ch in chars.by_ref() {
                            current_word.push(inner_ch);
                            if inner_ch == '}' {
                                break;
                            }
                        }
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
                        &mut current_word,
                        &mut in_word,
                        &mut word_quoted,
                        &mut skip_next_word,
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
        &mut current_word,
        &mut in_word,
        &mut word_quoted,
        &mut skip_next_word,
    );
    flush_segment(&mut out.segments, &mut current_words);
    out
}

fn consume_balanced_parens(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut inner = String::new();
    let mut depth = 1usize;
    for c in chars.by_ref() {
        match c {
            '(' => {
                depth += 1;
                inner.push(c);
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                inner.push(c);
            }
            _ => inner.push(c),
        }
    }
    inner
}

fn consume_backtick_inner(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut inner = String::new();
    while let Some(c) = chars.next() {
        if c == '`' {
            break;
        }
        if c == '\\'
            && let Some(next) = chars.next()
        {
            if matches!(next, '$' | '`' | '\\') {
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
