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

/// Derive an absolute base URL from the request when nothing is configured:
/// the visitor reached the service through this very host, so URLs derived
/// from it are correct for the same audience. `x-forwarded-proto` carries the
/// public scheme through a TLS-terminating proxy.
pub fn host_derived_base(headers: &axum::http::HeaderMap) -> String {
    use axum::http::header;
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if host.is_empty() || host.len() > 255 || host.bytes().any(|b| b < 0x21 || b == b'/') {
        return String::new();
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let scheme = if proto.eq_ignore_ascii_case("https") {
        "https"
    } else {
        "http"
    };
    format!("{scheme}://{host}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{header, HeaderMap, HeaderValue};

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

    fn headers_with(host: &str, forwarded_proto: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        if let Some(proto) = forwarded_proto {
            headers.insert("x-forwarded-proto", HeaderValue::from_str(proto).unwrap());
        }
        headers
    }

    #[test]
    fn bare_ip_and_port_derive_http_base() {
        let headers = headers_with("192.0.2.10:8790", None);
        assert_eq!(host_derived_base(&headers), "http://192.0.2.10:8790");
    }

    #[test]
    fn forwarded_proto_promotes_scheme_to_https() {
        let headers = headers_with("status.example.com", Some("https"));
        assert_eq!(host_derived_base(&headers), "https://status.example.com");
    }

    #[test]
    fn missing_or_unusable_host_yields_empty() {
        assert_eq!(host_derived_base(&HeaderMap::new()), "");
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(host_derived_base(&headers), "");
    }

    #[test]
    fn hostile_host_bytes_are_rejected() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            HeaderValue::from_str("evil.example/path").unwrap(),
        );
        assert_eq!(host_derived_base(&headers), "");
    }
}
