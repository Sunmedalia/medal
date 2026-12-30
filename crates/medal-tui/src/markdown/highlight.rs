//! 多语言源码语法高亮（支持 Rust / Python / JS / TS / Go / Shell / JSON / TOML 等）。

use ratatui::text::{Line, Span};

use crate::theme::ThemePalette;

pub(super) fn highlight_code_line(line: &str, lang: &str, theme: &ThemePalette) -> Line<'static> {
    if matches!(lang, "diff" | "patch") {
        let style = if line.starts_with('+') && !line.starts_with("+++") {
            theme.diff_add
        } else if line.starts_with('-') && !line.starts_with("---") {
            theme.diff_del
        } else if line.starts_with("@@") {
            theme.diff_hunk
        } else {
            theme.normal
        };
        return Line::from(Span::styled(line.to_owned(), style));
    }

    let comment_prefix = match lang {
        "python" | "py" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" | "ruby" | "rb" => {
            Some("#")
        }
        "sql" | "lua" | "hs" | "haskell" => Some("--"),
        "rust" | "rs" | "ts" | "tsx" | "js" | "jsx" | "go" | "c" | "cpp" | "cc" | "h" | "hpp"
        | "java" | "kt" | "kotlin" => Some("//"),
        _ => None,
    };

    let mut code_part = line;
    let mut comment_part: Option<&str> = None;

    if let Some(cp) = comment_prefix
        && let Some(idx) = find_unquoted_comment(line, cp, lang)
    {
        code_part = &line[..idx];
        comment_part = Some(&line[idx..]);
    }

    let mut spans = Vec::new();
    tokenize_code_segment(code_part, lang, theme, &mut spans);
    if let Some(comment) = comment_part {
        spans.push(Span::styled(comment.to_owned(), theme.code_comment));
    }
    Line::from(spans)
}

fn supports_backtick_quotes(lang: &str) -> bool {
    matches!(lang, "js" | "jsx" | "ts" | "tsx" | "go" | "sql")
}

fn supports_block_comments(lang: &str) -> bool {
    matches!(
        lang,
        "rust"
            | "rs"
            | "c"
            | "cpp"
            | "cc"
            | "h"
            | "hpp"
            | "java"
            | "kt"
            | "kotlin"
            | "css"
            | "sql"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
    )
}

fn rust_raw_string_len(text: &str, idx: usize) -> Option<usize> {
    if idx > 0
        && text[..idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let after_r = text[idx..].strip_prefix('r')?;
    let hashes = after_r.bytes().take_while(|&b| b == b'#').count();
    let body = after_r[hashes..].strip_prefix('"')?;
    let mut offset = 0usize;
    while let Some(pos) = body[offset..].find('"') {
        let q_idx = offset + pos;
        let after_q = &body[q_idx + 1..];
        if after_q.bytes().take(hashes).filter(|&b| b == b'#').count() == hashes {
            return Some(1 + hashes + 1 + q_idx + 1 + hashes);
        }
        offset = q_idx + 1;
    }
    Some(text.len() - idx)
}

fn is_rust_char_literal_end(after_quote: &str) -> Option<usize> {
    let mut chars = after_quote.chars();
    let first = chars.next()?;
    if first == '\'' {
        return None;
    }
    if first == '\\' {
        let esc = chars.next()?;
        let mut offset = 1 + esc.len_utf8();
        if esc == 'x' {
            for _ in 0..2 {
                offset += chars.next()?.len_utf8();
            }
        } else if esc == 'u' {
            if chars.next()? != '{' {
                return None;
            }
            offset += 1;
            loop {
                let c = chars.next()?;
                offset += c.len_utf8();
                if c == '}' {
                    break;
                }
            }
        }
        return (chars.next() == Some('\'')).then_some(offset + 1);
    }
    (chars.next() == Some('\'')).then_some(first.len_utf8() + 1)
}

fn find_unquoted_comment(line: &str, prefix: &str, lang: &str) -> Option<usize> {
    let is_rust = matches!(lang, "rust" | "rs");
    let backticks = supports_backtick_quotes(lang);
    let block_comments = supports_block_comments(lang);
    let mut in_quote: Option<char> = None;
    let mut in_block_comment = false;
    let mut escape = false;
    let mut idx = 0usize;

    while idx < line.len() {
        let rest = &line[idx..];
        let ch = rest.chars().next()?;
        if in_block_comment {
            if rest.starts_with("*/") {
                in_block_comment = false;
                idx += 2;
            } else {
                idx += ch.len_utf8();
            }
            continue;
        }
        if escape {
            escape = false;
            idx += ch.len_utf8();
            continue;
        }
        if ch == '\\' && in_quote.is_some() {
            escape = true;
            idx += 1;
            continue;
        }
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            idx += ch.len_utf8();
            continue;
        }
        if rest.starts_with(prefix) {
            return Some(idx);
        }
        if block_comments && rest.starts_with("/*") {
            in_block_comment = true;
            idx += 2;
            continue;
        }
        if is_rust
            && ch == 'r'
            && let Some(len) = rust_raw_string_len(line, idx)
        {
            idx += len;
            continue;
        }
        if ch == '"' || (backticks && ch == '`') {
            in_quote = Some(ch);
            idx += 1;
            continue;
        }
        if ch == '\'' {
            if is_rust {
                if let Some(len) = is_rust_char_literal_end(&line[idx + 1..]) {
                    idx += 1 + len;
                    continue;
                }
            } else {
                in_quote = Some('\'');
                idx += 1;
                continue;
            }
        }
        idx += ch.len_utf8();
    }
    None
}

fn tokenize_code_segment(
    segment: &str,
    lang: &str,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) {
    let is_rust = matches!(lang, "rust" | "rs");
    let block_comments = supports_block_comments(lang);
    let backticks = supports_backtick_quotes(lang);
    let mut idx = 0usize;
    let bytes = segment.as_bytes();
    while idx < bytes.len() {
        let ch = segment[idx..].chars().next().unwrap_or(' ');
        if block_comments && segment[idx..].starts_with("/*") {
            let end = segment[idx + 2..]
                .find("*/")
                .map_or(segment.len(), |rel| idx + 2 + rel + 2);
            spans.push(Span::styled(
                segment[idx..end].to_owned(),
                theme.code_comment,
            ));
            idx = end;
            continue;
        }
        if is_rust
            && ch == 'r'
            && let Some(len) = rust_raw_string_len(segment, idx)
        {
            spans.push(Span::styled(
                segment[idx..idx + len].to_owned(),
                theme.code_string,
            ));
            idx += len;
            continue;
        }
        if ch == '"' || (ch == '`' && backticks) {
            idx = consume_quoted_token(segment, idx, ch, theme, spans);
            continue;
        }
        if ch == '\'' {
            idx = consume_single_quote_token(segment, idx, lang, theme, spans);
            continue;
        }
        if ch == '#'
            && (segment[idx..].starts_with("#[") || segment[idx..].starts_with("#!["))
            && is_rust
        {
            idx = consume_attribute_bracket(segment, idx, theme, spans);
            continue;
        }
        if ch == '@'
            && segment[idx + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            let start = idx;
            idx += 1;
            while idx < bytes.len()
                && segment[idx..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
            {
                idx += 1;
            }
            spans.push(Span::styled(
                segment[start..idx].to_owned(),
                theme.code_attr,
            ));
            continue;
        }
        if ch.is_ascii_digit() {
            let start = idx;
            while idx < bytes.len()
                && segment[idx..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
            {
                idx += 1;
            }
            spans.push(Span::styled(
                segment[start..idx].to_owned(),
                theme.code_number,
            ));
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            idx = consume_identifier_token(segment, idx, lang, theme, spans);
            continue;
        }

        let start = idx;
        idx += ch.len_utf8();
        while idx < bytes.len() {
            let next = segment[idx..].chars().next().unwrap_or(' ');
            if matches!(next, '"' | '\'' | '`' | '#' | '@')
                || (block_comments && segment[idx..].starts_with("/*"))
                || next.is_ascii_digit()
                || next.is_ascii_alphabetic()
                || next == '_'
            {
                break;
            }
            idx += next.len_utf8();
        }
        spans.push(Span::styled(segment[start..idx].to_owned(), theme.normal));
    }
}

fn consume_quoted_token(
    segment: &str,
    mut idx: usize,
    quote: char,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    let start = idx;
    idx += quote.len_utf8();
    let mut esc = false;
    while idx < segment.len() {
        let c = segment[idx..].chars().next().unwrap_or(' ');
        idx += c.len_utf8();
        if esc {
            esc = false;
            continue;
        }
        if c == '\\' {
            esc = true;
        } else if c == quote {
            break;
        }
    }
    spans.push(Span::styled(
        segment[start..idx].to_owned(),
        theme.code_string,
    ));
    idx
}

fn consume_single_quote_token(
    segment: &str,
    idx: usize,
    lang: &str,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    if matches!(lang, "rust" | "rs") {
        let after = &segment[idx + 1..];
        let mut chars = after.chars();
        if let Some(c1) = chars.next()
            && (c1.is_ascii_alphabetic() || c1 == '_')
            && chars.next() != Some('\'')
        {
            let mut end = idx + 1 + c1.len_utf8();
            while end < segment.len()
                && segment[end..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                end += 1;
            }
            spans.push(Span::styled(segment[idx..end].to_owned(), theme.code_type));
            return end;
        }
    }
    consume_quoted_token(segment, idx, '\'', theme, spans)
}

fn consume_attribute_bracket(
    segment: &str,
    mut idx: usize,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    let start = idx;
    let mut depth = 0usize;
    while idx < segment.len() {
        let c = segment[idx..].chars().next().unwrap_or(' ');
        idx += c.len_utf8();
        if c == '[' {
            depth += 1;
        } else if c == ']' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                break;
            }
        }
    }
    spans.push(Span::styled(
        segment[start..idx].to_owned(),
        theme.code_attr,
    ));
    idx
}

fn consume_identifier_token(
    segment: &str,
    mut idx: usize,
    lang: &str,
    theme: &ThemePalette,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    let start = idx;
    while idx < segment.len()
        && segment[idx..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        idx += 1;
    }
    let word = &segment[start..idx];
    let rest_trimmed = segment[idx..].trim_start();
    let next_ch = rest_trimmed.chars().next();
    let style = if is_keyword(word, lang) {
        theme.code_keyword
    } else if matches!(lang, "toml" | "yaml" | "yml" | "json") && matches!(next_ch, Some(':' | '='))
    {
        theme.code_type
    } else if next_ch == Some('(') {
        theme.code_fn
    } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        theme.code_type
    } else {
        theme.normal
    };
    spans.push(Span::styled(word.to_owned(), style));
    idx
}

const RUST_KW: &[&str] = &[
    "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "for", "in", "while", "loop",
    "if", "else", "match", "return", "async", "await", "use", "mod", "crate", "self", "Self",
    "const", "static", "type", "where", "true", "false",
];
const PY_KW: &[&str] = &[
    "def", "class", "import", "from", "as", "if", "elif", "else", "for", "while", "return",
    "yield", "async", "await", "with", "try", "except", "lambda", "True", "False", "None",
];
const JS_KW: &[&str] = &[
    "function",
    "const",
    "let",
    "var",
    "type",
    "interface",
    "export",
    "import",
    "from",
    "if",
    "else",
    "for",
    "while",
    "return",
    "async",
    "await",
    "class",
    "extends",
    "true",
    "false",
    "null",
    "undefined",
];
const GO_KW: &[&str] = &[
    "func",
    "package",
    "import",
    "type",
    "struct",
    "interface",
    "var",
    "const",
    "if",
    "else",
    "for",
    "range",
    "switch",
    "case",
    "return",
    "defer",
    "go",
    "select",
    "chan",
    "true",
    "false",
    "nil",
];
const C_JAVA_KW: &[&str] = &[
    "class",
    "struct",
    "enum",
    "public",
    "private",
    "protected",
    "static",
    "final",
    "const",
    "void",
    "return",
    "if",
    "else",
    "for",
    "while",
    "switch",
    "case",
    "import",
    "include",
    "namespace",
    "using",
    "new",
    "true",
    "false",
    "null",
    "nullptr",
];
const SQL_KW: &[&str] = &[
    "SELECT", "FROM", "WHERE", "JOIN", "LEFT", "RIGHT", "INNER", "ON", "GROUP", "BY", "ORDER",
    "LIMIT", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "CREATE", "TABLE", "AS", "AND",
    "OR", "NOT", "NULL",
];
const CONFIG_KW: &[&str] = &["true", "false", "null"];
const SHELL_KW: &[&str] = &[
    "if", "then", "else", "fi", "for", "do", "done", "case", "esac", "export",
];

fn is_keyword(word: &str, lang: &str) -> bool {
    match lang {
        "rust" | "rs" => RUST_KW.contains(&word),
        "python" | "py" => PY_KW.contains(&word),
        "ts" | "tsx" | "js" | "jsx" => JS_KW.contains(&word),
        "go" => GO_KW.contains(&word),
        "c" | "cpp" | "cc" | "h" | "hpp" | "java" | "kt" | "kotlin" => C_JAVA_KW.contains(&word),
        "sql" => SQL_KW.iter().any(|k| k.eq_ignore_ascii_case(word)),
        "json" | "toml" | "yaml" | "yml" => CONFIG_KW.contains(&word),
        "sh" | "bash" | "zsh" => SHELL_KW.contains(&word),
        _ => false,
    }
}
