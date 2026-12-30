use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;

use super::MAX_RETRY_AFTER;

/// 解析 HTTP `Retry-After` 及常见厂商速率限制重置头并叠加正向随机 Jitter（上限 120s）。
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    parse_retry_after_raw(headers, SystemTime::now()).map(add_retry_jitter)
}

/// 确定性解析服务端退避头（不含随机 Jitter，上限 [`MAX_RETRY_AFTER`]），便于单测精确验证：
/// - `retry-after-ms`（毫秒整数/小数）；
/// - `retry-after`（整数秒、小数秒或 RFC 7231 IMF-fixdate）；
/// - `x-ratelimit-reset-requests` / `x-ratelimit-reset-tokens`（以及 Anthropic 对应重置头，
///   支持 `1m30s`/`500ms` 组合时长、秒数或 RFC 3339 时间戳，同时存在时取较大值）。
pub(crate) fn parse_retry_after_raw(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(raw_ms) = header_str(headers, "retry-after-ms")
        && let Some(dur) = parse_decimal_millis(raw_ms)
    {
        return Some(dur.min(MAX_RETRY_AFTER));
    }

    if let Some(raw) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = raw.trim();
        if let Some(dur) = parse_decimal_seconds(trimmed) {
            return Some(dur.min(MAX_RETRY_AFTER));
        }
        if let Some(dur) = parse_http_date(trimmed, now) {
            return Some(dur.min(MAX_RETRY_AFTER));
        }
    }

    let mut reset_max: Option<Duration> = None;
    for name in [
        "x-ratelimit-reset-requests",
        "x-ratelimit-reset-tokens",
        "anthropic-ratelimit-requests-reset",
        "anthropic-ratelimit-tokens-reset",
    ] {
        if let Some(raw) = header_str(headers, name)
            && let Some(dur) = parse_reset_duration(raw, now)
        {
            reset_max = Some(match reset_max {
                Some(prev) => prev.max(dur),
                None => dur,
            });
        }
    }

    reset_max.map(|d| d.min(MAX_RETRY_AFTER))
}

fn add_retry_jitter(base: Duration) -> Duration {
    if base >= MAX_RETRY_AFTER {
        return MAX_RETRY_AFTER;
    }
    if base.is_zero() {
        return Duration::from_millis(fastrand::u64(0..=100));
    }
    let tenth_ms = u64::try_from(base.as_millis() / 10).unwrap_or(1_000);
    let max_jitter_ms = tenth_ms.clamp(50, 1_000);
    let extra = Duration::from_millis(fastrand::u64(0..=max_jitter_ms));
    base.saturating_add(extra).min(MAX_RETRY_AFTER)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

fn parse_decimal_seconds(raw: &str) -> Option<Duration> {
    if raw.is_empty() {
        return None;
    }
    let secs: f64 = raw.parse().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(
        secs.min(MAX_RETRY_AFTER.as_secs_f64()),
    ))
}

fn parse_decimal_millis(raw: &str) -> Option<Duration> {
    if raw.is_empty() {
        return None;
    }
    let ms: f64 = raw.parse().ok()?;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    let secs = (ms / 1_000.0).min(MAX_RETRY_AFTER.as_secs_f64());
    Some(Duration::from_secs_f64(secs))
}

fn parse_reset_duration(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(dur) = parse_decimal_seconds(trimmed) {
        return Some(dur);
    }
    if let Some(dur) = parse_go_style_duration(trimmed) {
        return Some(dur);
    }
    if let Some(dur) = parse_rfc3339_utc(trimmed, now) {
        return Some(dur);
    }
    parse_http_date(trimmed, now)
}

/// 解析 Go / OpenAI 风格的组合时长（例如 `"250µs"`、`"500us"`、`"1500ns"`、`"500ms"`、`"1s"`、`"1m30s"`、`"2m0.5s"`、`"1h2m3s"`）。
pub(super) fn parse_go_style_duration(raw: &str) -> Option<Duration> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut total_secs = 0.0_f64;
    let mut parsed_any = false;

    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        if i == num_start {
            return None;
        }
        let val: f64 = raw.get(num_start..i)?.parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }

        let unit_start = i;
        for ch in raw[i..].chars() {
            if ch.is_alphabetic() || ch == '\u{00B5}' || ch == '\u{03BC}' {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        let unit = raw.get(unit_start..i)?;
        let mult = match unit {
            "ns" => 1e-9,
            "us" | "µs" | "μs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3_600.0,
            "d" => 86_400.0,
            _ => return None,
        };
        total_secs += val * mult;
        parsed_any = true;
    }

    if !parsed_any || !total_secs.is_finite() {
        return None;
    }
    Some(Duration::from_secs_f64(
        total_secs.min(MAX_RETRY_AFTER.as_secs_f64()),
    ))
}

/// 解析 RFC 7231 IMF-fixdate（例如 `"Wed, 21 Oct 2015 07:28:00 GMT"`）。
fn parse_http_date(raw: &str, now: SystemTime) -> Option<Duration> {
    let rest = raw.split_once(',')?.1.trim();
    let parts: Vec<&str> = rest.split_ascii_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month = parse_month_abbr(parts[1])?;
    let year: i64 = parts[2].parse().ok()?;
    let (hour, minute, second) = parse_hms(parts[3])?;
    if !parts[4].eq_ignore_ascii_case("GMT") && !parts[4].eq_ignore_ascii_case("UTC") {
        return None;
    }
    let target_unix = civil_to_unix_secs(year, month, day, hour, minute, second)?;
    let now_unix = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(target_unix.saturating_sub(now_unix)))
}

/// 解析简单 RFC 3339 UTC 时间戳（例如 `"2026-12-30T03:00:00Z"`、`"+00:00"`、`"-00:00"` 或含小数秒）。
fn parse_rfc3339_utc(raw: &str, now: SystemTime) -> Option<Duration> {
    let stripped = raw
        .strip_suffix('Z')
        .or_else(|| raw.strip_suffix('z'))
        .or_else(|| raw.strip_suffix("+00:00"))
        .or_else(|| raw.strip_suffix("-00:00"))?;
    let (date_part, time_part) = stripped
        .split_once('T')
        .or_else(|| stripped.split_once('t'))?;
    let mut date_it = date_part.split('-');
    let year: i64 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;
    if date_it.next().is_some() {
        return None;
    }
    let time_whole = time_part.split('.').next()?;
    let (hour, minute, second) = parse_hms(time_whole)?;
    let target_unix = civil_to_unix_secs(year, month, day, hour, minute, second)?;
    let now_unix = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(target_unix.saturating_sub(now_unix)))
}

fn parse_month_abbr(abbr: &str) -> Option<u32> {
    match abbr.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_hms(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second.min(59)))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

fn civil_to_unix_secs(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<u64> {
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let max_day = days_in_month(year, month)?;
    if day == 0 || day > max_day {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;
    let secs = days_since_epoch
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600)?
        .checked_add(i64::from(minute) * 60)?
        .checked_add(i64::from(second))?;
    u64::try_from(secs).ok()
}
