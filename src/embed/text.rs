//! Server-side text measurement, truncation and XML escaping.
//!
//! Width model (per spec): visual width counts ASCII chars as 1 and every
//! non-ASCII char (CJK, symbols, accented letters) as 2; the pixel width is
//! `visual_width * font_size * 0.6`, rounded to the nearest integer. The model
//! deliberately overestimates for most Latin text so truncation errs on the
//! safe side.

/// Visual width in half-width units: ASCII = 1, non-ASCII = 2.
pub(crate) fn visual_width(s: &str) -> u32 {
    s.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

/// Estimated pixel width of `s` at `font_size`.
pub(crate) fn text_width_px(s: &str, font_size: u32) -> u32 {
    (visual_width(s) as f64 * font_size as f64 * 0.6).round() as u32
}

/// Truncate `s` so its estimated width fits `max_px`. If truncation is needed,
/// the result ends with a single ellipsis `…` and the second return value is
/// `true` (the caller then embeds the full text in a `<title>`).
pub(crate) fn truncate_to_width(s: &str, font_size: u32, max_px: u32) -> (String, bool) {
    if text_width_px(s, font_size) <= max_px {
        return (s.to_string(), false);
    }
    let ellipsis = '…';
    let mut out = String::new();
    for ch in s.chars() {
        let mut candidate = out.clone();
        candidate.push(ch);
        candidate.push(ellipsis);
        if text_width_px(&candidate, font_size) > max_px {
            break;
        }
        out.push(ch);
    }
    out.push(ellipsis);
    (out, true)
}

/// XML-escape text content and attribute values. Escapes all five predefined
/// entities so the result is safe in either context.
pub(crate) fn xe(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn visual_width_counts_ascii_one_cjk_two() {
        assert_eq!(visual_width(""), 0);
        assert_eq!(visual_width("abc"), 3);
        assert_eq!(visual_width("汉字"), 4);
        assert_eq!(visual_width("a汉"), 3);
        assert_eq!(visual_width("TokenSwitch"), 11);
    }

    #[test]
    fn width_formula_is_visual_width_times_font_times_point_six() {
        // 3 ASCII units * 10px * 0.6 = 18
        assert_eq!(text_width_px("abc", 10), 18);
        // 4 units (two CJK) * 10px * 0.6 = 24
        assert_eq!(text_width_px("汉字", 10), 24);
        // rounding: 1 unit * 13 * 0.6 = 7.8 -> 8
        assert_eq!(text_width_px("a", 13), 8);
    }

    #[test]
    fn truncation_only_when_needed() {
        let (out, truncated) = truncate_to_width("abc", 10, 100);
        assert_eq!(out, "abc");
        assert!(!truncated);
    }

    #[test]
    fn truncation_adds_ellipsis_and_fits() {
        let (out, truncated) = truncate_to_width("abcdefghijklmnop", 10, 40);
        assert!(truncated);
        assert!(out.ends_with('…'));
        assert!(text_width_px(&out, 10) <= 40);
        assert!(out.len() < "abcdefghijklmnop".len());
    }

    #[test]
    fn truncation_handles_cjk() {
        let (out, truncated) = truncate_to_width("兼容性矩阵测试环境", 10, 40);
        assert!(truncated);
        assert!(out.ends_with('…'));
        assert!(text_width_px(&out, 10) <= 40);
    }

    #[test]
    fn escaping_covers_all_five_entities() {
        assert_eq!(
            xe("<script>alert(\"x\")&'y'</script>"),
            "&lt;script&gt;alert(&quot;x&quot;)&amp;&apos;y&apos;&lt;/script&gt;"
        );
        assert_eq!(xe("plain"), "plain");
    }
}
