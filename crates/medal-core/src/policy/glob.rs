//! 轻量级通配符（`*` / `?`）匹配算法（线性最坏时间，无回溯爆炸）。

/// （基于 `Vec<char>`），从根本上免疫恶意通配符导致的指数回溯（ReDoS）。
pub fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        return glob_match_bytes(pattern.as_bytes(), text.as_bytes());
    }
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let text_chars: Vec<char> = text.chars().collect();
    glob_match_slice(&pattern_chars, &text_chars)
}

/// 针对已转小写的 ASCII 模式执行零分配大小写不敏感通配符匹配；遇非 ASCII 时安全回退至完整 Unicode 折叠。
pub(crate) fn glob_match_lower_pattern_ci(pattern_lower: &str, text: &str) -> bool {
    if pattern_lower.is_ascii() && text.is_ascii() {
        return glob_match_bytes_ascii_ci(pattern_lower.as_bytes(), text.as_bytes());
    }
    let text_lower = text.to_lowercase();
    glob_match(pattern_lower, &text_lower)
}

fn glob_match_bytes_ascii_ci(pattern_lower: &[u8], text: &[u8]) -> bool {
    let (mut pat_idx, mut txt_idx) = (0, 0);
    let mut wildcard_pat_idx: Option<usize> = None;
    let mut wildcard_txt_idx = 0;

    while txt_idx < text.len() {
        if pat_idx < pattern_lower.len()
            && (pattern_lower[pat_idx] == b'?'
                || pattern_lower[pat_idx] == text[txt_idx].to_ascii_lowercase())
        {
            pat_idx += 1;
            txt_idx += 1;
        } else if pat_idx < pattern_lower.len() && pattern_lower[pat_idx] == b'*' {
            wildcard_pat_idx = Some(pat_idx);
            pat_idx += 1;
            wildcard_txt_idx = txt_idx;
        } else if let Some(saved_pat) = wildcard_pat_idx {
            pat_idx = saved_pat + 1;
            wildcard_txt_idx += 1;
            txt_idx = wildcard_txt_idx;
        } else {
            return false;
        }
    }

    while pat_idx < pattern_lower.len() && pattern_lower[pat_idx] == b'*' {
        pat_idx += 1;
    }

    pat_idx == pattern_lower.len()
}

fn glob_match_bytes(pattern: &[u8], text: &[u8]) -> bool {
    let (mut pat_idx, mut txt_idx) = (0, 0);
    let mut wildcard_pat_idx: Option<usize> = None;
    let mut wildcard_txt_idx = 0;

    while txt_idx < text.len() {
        if pat_idx < pattern.len()
            && (pattern[pat_idx] == b'?' || pattern[pat_idx] == text[txt_idx])
        {
            pat_idx += 1;
            txt_idx += 1;
        } else if pat_idx < pattern.len() && pattern[pat_idx] == b'*' {
            wildcard_pat_idx = Some(pat_idx);
            pat_idx += 1;
            wildcard_txt_idx = txt_idx;
        } else if let Some(saved_pat) = wildcard_pat_idx {
            pat_idx = saved_pat + 1;
            wildcard_txt_idx += 1;
            txt_idx = wildcard_txt_idx;
        } else {
            return false;
        }
    }

    while pat_idx < pattern.len() && pattern[pat_idx] == b'*' {
        pat_idx += 1;
    }

    pat_idx == pattern.len()
}

fn glob_match_slice(pattern_chars: &[char], text_chars: &[char]) -> bool {
    let (mut pat_idx, mut txt_idx) = (0, 0);
    let mut wildcard_pat_idx: Option<usize> = None;
    let mut wildcard_txt_idx = 0;

    while txt_idx < text_chars.len() {
        if pat_idx < pattern_chars.len()
            && (pattern_chars[pat_idx] == '?' || pattern_chars[pat_idx] == text_chars[txt_idx])
        {
            pat_idx += 1;
            txt_idx += 1;
        } else if pat_idx < pattern_chars.len() && pattern_chars[pat_idx] == '*' {
            wildcard_pat_idx = Some(pat_idx);
            pat_idx += 1;
            wildcard_txt_idx = txt_idx;
        } else if let Some(saved_pat) = wildcard_pat_idx {
            pat_idx = saved_pat + 1;
            wildcard_txt_idx += 1;
            txt_idx = wildcard_txt_idx;
        } else {
            return false;
        }
    }

    while pat_idx < pattern_chars.len() && pattern_chars[pat_idx] == '*' {
        pat_idx += 1;
    }

    pat_idx == pattern_chars.len()
}
