//! POSIX Shell `$IFS` 分词判定、Heredoc 正文消费与 `case ... esac` 状态机辅助函数。

use std::collections::VecDeque;

use super::quotes::{consume_backtick_inner, consume_balanced_parens};
use super::{ParsedShellCommand, merge_nested_shell, peek_char};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HeredocTarget {
    CurrentSegment,
    Segment(usize),
    Detached,
}

pub(super) struct PendingHeredoc {
    pub(super) delimiter: String,
    pub(super) strip_tabs: bool,
    pub(super) quoted: bool,
    pub(super) target: HeredocTarget,
}

pub(super) fn is_unbraced_ifs_ahead(rest: &str) -> bool {
    rest.strip_prefix("IFS").is_some_and(|after| {
        after
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
    })
}

pub(super) fn is_ifs_var_expr(expr: &str) -> bool {
    expr == "IFS"
        || expr.strip_prefix("IFS").is_some_and(|after| {
            after
                .chars()
                .next()
                .is_some_and(|c| matches!(c, ':' | '-' | '+' | '=' | '?' | '#' | '%' | '/'))
        })
}

pub(super) fn parse_heredoc_delimiter(chars: &mut std::str::Chars<'_>) -> Option<(String, bool)> {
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

pub(super) fn consume_pending_heredocs(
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CaseFrameState {
    AfterCase,
    ExpectIn,
    InPattern,
    InBody,
}

pub(super) struct CaseFrame {
    pub(super) paren_depth: usize,
    pub(super) state: CaseFrameState,
}

pub(super) fn finish_case_word(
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
