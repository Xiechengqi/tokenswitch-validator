//! Inline 16x16 icons, keyed by agent/provider icon key.
//!
//! Every icon is simple geometry drawn on a 16x16 grid, small enough to inline
//! once per header. The `devin` / `codebuddy` / `codex` / `claude-code` /
//! `workbuddy` marks are simplified geometric readings of the brand SVGs in
//! `assets/icons/` (flat brand colors; the original gradients, masks and fine
//! paths do not survive a 16px reduction and camo proxying anyway).
//!
//! PLACEHOLDER STATUS: `opencode`, `pi` and `grok` have no reference art in
//! `assets/icons/`; their marks here are deliberately simple geometric
//! placeholders (overlapping windows / a pi glyph / a slashed circle), not
//! brand-derived. They should be replaced once official art is audited.
//!
//! Unknown keys fall back to a circle with the key's first letter.

use super::text::xe;

const CLAUDE_CODE: &str = concat!(
    "<rect x=\"1.5\" y=\"3\" width=\"13\" height=\"10\" rx=\"2.5\" fill=\"#D97757\"/>",
    "<rect x=\"4.6\" y=\"6\" width=\"2.2\" height=\"3\" rx=\"0.6\" fill=\"#fff\"/>",
    "<rect x=\"9.2\" y=\"6\" width=\"2.2\" height=\"3\" rx=\"0.6\" fill=\"#fff\"/>"
);

// Three pointy-top hexagons (radius ~3.4) in Devin's three brand colors.
const DEVIN: &str = concat!(
    "<path d=\"M5 6.8 L7.94 8.5 L7.94 11.9 L5 13.6 L2.06 11.9 L2.06 8.5 Z\" fill=\"#0294DE\"/>",
    "<path d=\"M11 6.8 L13.94 8.5 L13.94 11.9 L11 13.6 L8.06 11.9 L8.06 8.5 Z\" fill=\"#21C19A\"/>",
    "<path d=\"M8 1.5 L10.94 3.2 L10.94 6.6 L8 8.3 L5.06 6.6 L5.06 3.2 Z\" fill=\"#3969CA\"/>"
);

const CODEX: &str = concat!(
    "<rect x=\"1\" y=\"1\" width=\"14\" height=\"14\" rx=\"3.5\" fill=\"#7A9DFF\"/>",
    "<rect x=\"4\" y=\"7.3\" width=\"8\" height=\"1.6\" rx=\"0.8\" fill=\"#fff\"/>"
);

const CODEBUDDY: &str = concat!(
    "<rect x=\"1\" y=\"1\" width=\"14\" height=\"14\" rx=\"3.5\" fill=\"#6C4DFF\"/>",
    "<circle cx=\"5.5\" cy=\"9.5\" r=\"1.4\" fill=\"#fff\"/>",
    "<circle cx=\"10.3\" cy=\"6\" r=\"1.4\" fill=\"#fff\"/>"
);

const WORKBUDDY: &str = concat!(
    "<rect x=\"1\" y=\"1\" width=\"14\" height=\"14\" rx=\"3.5\" fill=\"#0EC7A8\"/>",
    "<rect x=\"4.6\" y=\"5\" width=\"2\" height=\"4\" rx=\"1\" fill=\"#fff\"/>",
    "<rect x=\"9.4\" y=\"5\" width=\"2\" height=\"4\" rx=\"1\" fill=\"#fff\"/>"
);

// PLACEHOLDER: not brand-derived, no reference art in assets/icons/.
const OPENCODE: &str = concat!(
    "<rect x=\"2\" y=\"2\" width=\"9\" height=\"9\" rx=\"1.5\" fill=\"none\" stroke=\"#6B7280\" stroke-width=\"1.6\"/>",
    "<rect x=\"5\" y=\"5\" width=\"9\" height=\"9\" rx=\"1.5\" fill=\"none\" stroke=\"#6B7280\" stroke-width=\"1.6\"/>"
);

// PLACEHOLDER: not brand-derived, no reference art in assets/icons/.
const PI: &str = concat!(
    "<path d=\"M3.5 4 L12.5 4\" stroke=\"#0EA5E9\" stroke-width=\"1.7\" stroke-linecap=\"round\" fill=\"none\"/>",
    "<path d=\"M6 4 L6 12.5\" stroke=\"#0EA5E9\" stroke-width=\"1.7\" stroke-linecap=\"round\" fill=\"none\"/>",
    "<path d=\"M10 4 L10 12.5\" stroke=\"#0EA5E9\" stroke-width=\"1.7\" stroke-linecap=\"round\" fill=\"none\"/>"
);

// PLACEHOLDER: not brand-derived, no reference art in assets/icons/.
const GROK: &str = concat!(
    "<circle cx=\"8\" cy=\"8\" r=\"5.5\" fill=\"none\" stroke=\"#71717A\" stroke-width=\"1.7\"/>",
    "<path d=\"M4.5 11.5 L11.5 4.5\" stroke=\"#71717A\" stroke-width=\"1.7\" stroke-linecap=\"round\"/>"
);

fn known_icon(key: &str) -> Option<&'static str> {
    match key {
        "claude-code" | "claude" | "claude_code" => Some(CLAUDE_CODE),
        "devin" => Some(DEVIN),
        "codex" => Some(CODEX),
        "codebuddy" => Some(CODEBUDDY),
        "workbuddy" => Some(WORKBUDDY),
        "opencode" => Some(OPENCODE),
        "pi" => Some(PI),
        "grok" => Some(GROK),
        _ => None,
    }
}

/// Keys that are simple geometric placeholders rather than brand-derived art.
pub(crate) fn is_placeholder(key: &str) -> bool {
    matches!(key, "opencode" | "pi" | "grok")
}

/// Push the icon for `key` at position (`x`, `y`), scaled to `size` px
/// (native grid is 16x16). Unknown keys render as a first-letter circle.
pub(crate) fn push_icon(out: &mut String, key: &str, x: f64, y: f64, size: f64) {
    let scale = size / 16.0;
    out.push_str(&format!(
        "<g transform=\"translate({} {}) scale({})\">",
        fmt_num(x),
        fmt_num(y),
        fmt_num(scale)
    ));
    if let Some(body) = known_icon(key) {
        out.push_str(body);
    } else {
        // First-letter circle fallback for unknown keys.
        let letter = key
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or('?');
        out.push_str("<circle cx=\"8\" cy=\"8\" r=\"7.5\" fill=\"#94A3B8\"/>");
        out.push_str(&format!(
            "<text x=\"8\" y=\"11\" text-anchor=\"middle\" font-size=\"9\" fill=\"#fff\">{}</text>",
            xe(&letter.to_string())
        ));
    }
    out.push_str("</g>");
}

/// Format a coordinate with at most two decimals, dropping trailing zeros
/// (10.0 -> "10", 2.5 -> "2.5", 0.75 -> "0.75").
pub(crate) fn fmt_num(v: f64) -> String {
    let rounded = (v * 100.0).round() / 100.0;
    if rounded == rounded.trunc() {
        format!("{}", rounded as i64)
    } else {
        let s = format!("{:.2}", rounded);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn known_keys_render_inline_geometry() {
        for key in [
            "claude-code",
            "devin",
            "codex",
            "codebuddy",
            "workbuddy",
            "opencode",
            "pi",
            "grok",
        ] {
            let mut s = String::new();
            push_icon(&mut s, key, 0.0, 0.0, 16.0);
            assert!(!s.contains("circle cx=\"8\" cy=\"8\" r=\"7.5\""), "{key} should not fall back");
        }
    }

    #[test]
    fn unknown_key_falls_back_to_letter_circle() {
        let mut s = String::new();
        push_icon(&mut s, "zed", 0.0, 0.0, 16.0);
        assert!(s.contains("r=\"7.5\""));
        assert!(s.contains(">Z</text>"));
    }

    #[test]
    fn empty_key_falls_back_to_question_mark() {
        let mut s = String::new();
        push_icon(&mut s, "", 0.0, 0.0, 16.0);
        assert!(s.contains(">?</text>"));
    }

    #[test]
    fn placeholders_are_flagged() {
        assert!(is_placeholder("opencode"));
        assert!(is_placeholder("pi"));
        assert!(is_placeholder("grok"));
        assert!(!is_placeholder("devin"));
    }

    #[test]
    fn num_formatting_trims_point_zero() {
        assert_eq!(fmt_num(10.0), "10");
        assert_eq!(fmt_num(2.5), "2.5");
        assert_eq!(fmt_num(0.75), "0.75"); // icon scale must survive intact
        assert_eq!(fmt_num(29.55), "29.55");
    }
}
