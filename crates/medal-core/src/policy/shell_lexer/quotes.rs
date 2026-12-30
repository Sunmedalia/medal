//! POSIX Shell 引号解码、参数展开（`${...}`）与嵌套命令替换（`$(...)` / `` `...` ``）扫描器。

use super::super::shell_policy::MAX_SHELL_EVAL_DEPTH;
use super::heredoc::{CaseFrame, CaseFrameState, finish_case_word};
use super::{ParsedShellCommand, merge_nested_shell, peek_char};

#[allow(clippy::too_many_lines)]
pub(super) fn consume_and_scan_brace_expansion(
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

pub(super) fn consume_ansi_c_quote(chars: &mut std::str::Chars<'_>, out_word: &mut String) -> bool {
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

#[allow(clippy::too_many_lines)]
pub(super) fn consume_balanced_parens(chars: &mut std::str::Chars<'_>) -> String {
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

pub(super) fn consume_backtick_inner(
    chars: &mut std::str::Chars<'_>,
    in_double_quotes: bool,
) -> String {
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
