//! Small shared helpers.

use anyhow::Result;
use sha2::Digest;

pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = sha2::Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

pub fn sha256_file(path: &std::path::Path) -> Result<String> {
    Ok(sha256_hex(&std::fs::read(path)?))
}

/// Random lowercase hex string of `len` chars.
pub fn random_hex(len: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| char::from_digit(rng.gen_range(0..16), 16).unwrap())
        .collect()
}

/// Random numeric code of `digits` digits, not starting with zero.
pub fn random_digits(digits: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let mut s = String::with_capacity(digits);
    for i in 0..digits {
        let lo = if i == 0 { 1 } else { 0 };
        s.push(char::from_digit(rng.gen_range(lo..10), 10).unwrap());
    }
    s
}

/// Random alphanumeric token suitable for secrets.
pub fn random_token(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Keep the first and last `half` KiB of a large blob, joined with a marker.
pub fn head_tail_excerpt(text: &str, half_kib: usize) -> String {
    let limit = half_kib * 1024;
    if text.len() <= limit * 2 {
        return text.to_string();
    }
    let head = floor_char_boundary(text, limit);
    let tail_start = ceil_char_boundary(text, text.len() - limit);
    format!(
        "{}\n\n… [{} bytes omitted] …\n\n{}",
        &text[..head],
        text.len() - head - (text.len() - tail_start),
        &text[tail_start..]
    )
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Truncate a string to at most `max_chars` characters, adding an ellipsis when cut.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Format unix millis in a fixed UTC offset as `YYYY-MM-DD HH:MM`.
pub fn format_time(millis: i64, offset_minutes: i64) -> String {
    let secs = millis / 1000 + offset_minutes * 60;
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
        None => String::new(),
    }
}

pub fn format_date(millis: i64, offset_minutes: i64) -> String {
    let secs = millis / 1000 + offset_minutes * 60;
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(dt) => dt.format("%Y-%m-%d").to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpt_small_is_identity() {
        assert_eq!(head_tail_excerpt("hello", 1), "hello");
    }

    #[test]
    fn excerpt_large_has_marker() {
        let big = "a".repeat(5000);
        let out = head_tail_excerpt(&big, 1);
        assert!(out.contains("omitted"));
        assert!(out.len() < 3000);
    }

    #[test]
    fn random_hex_len() {
        assert_eq!(random_hex(16).len(), 16);
        assert_eq!(random_digits(6).len(), 6);
        assert!(!random_digits(6).starts_with('0'));
    }
}
