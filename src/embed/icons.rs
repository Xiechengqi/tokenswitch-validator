//! Real brand logos, inlined once per render as `<symbol>` and stamped out
//! with `<use>`.
//!
//! Art sources, all frozen audited material:
//! - `assets/icons/*.svg` — brand SVGs curated in this repo (agent CLIs plus
//!   Devin/WorkBuddy), including the official Pi letterform and the Freehand
//!   badge mirrored from their upstream repos;
//! - `crate::provider_icons` — the TokenSwitch Router's frozen frontend
//!   catalog (Anthropic/OpenAI/DeepSeek/Grok/OpenCode).
//!
//! Source documents are full SVG files with their own viewBox; they are
//! emitted as `<symbol>` elements so `<use width height>` scales them
//! losslessly. Gradient/clip ids are namespaced per brand key because several
//! documents collide otherwise (`gradient_0`, `b0`…). Icons whose glyphs rely
//! on inherited fills (the simple-icons style single-path marks) are painted
//! through `fill="currentColor"` on the `<use>`: either their fixed brand
//! color or — for the near-black marks that would vanish on the dark theme —
//! the palette's theme-adaptive `.icc` color. Unknown keys fall back to a
//! first-letter circle.

use super::text::xe;

const ASSET_CLAUDE_CODE: &str = include_str!("../../assets/icons/claude-code.svg");
const ASSET_CODEX: &str = include_str!("../../assets/icons/codex.svg");
const ASSET_CODEBUDDY: &str = include_str!("../../assets/icons/codebuddy.svg");
const ASSET_DEVIN: &str = include_str!("../../assets/icons/devin.svg");
const ASSET_WORKBUDDY: &str = include_str!("../../assets/icons/workbuddy.svg");
const ASSET_PI: &str = include_str!("../../assets/icons/pi.svg");
const ASSET_FREEHAND: &str = include_str!("../../assets/icons/freehand.svg");

/// How a mark that inherits its fill should be painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paint {
    /// Fixed brand color, valid on both themes.
    Brand(&'static str),
    /// Near-black or genuinely monochrome marks: follow the palette so they
    /// stay visible on either theme.
    ThemeAdaptive,
    /// Multi-color art carrying its own fills; no painting needed.
    Intrinsic,
}

struct BrandIcon {
    view_box: String,
    body: String,
    #[cfg(test)]
    paint: Paint,
}

/// Extract the viewBox and inner content of a frozen SVG document. These are
/// audited static assets, so a scan is sufficient; malformed input simply
/// yields `None` and the caller falls back.
fn parse_svg_document(raw: &str) -> Option<(String, String)> {
    let vb_start = raw.find("viewBox=\"")? + "viewBox=\"".len();
    let vb_end = raw[vb_start..].find('"')? + vb_start;
    let view_box = raw[vb_start..vb_end].to_string();
    let tag_end = raw[vb_end..].find('>')? + vb_end;
    let inner_end = raw.rfind("</svg>")?;
    if inner_end <= tag_end {
        return None;
    }
    Some((view_box, raw[tag_end + 1..inner_end].to_string()))
}

/// Namespace every id definition and reference inside one document with the
/// brand prefix so that several source documents can coexist in one output.
fn namespace_ids(body: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(body.len() + 128);
    let mut rest = body;
    // Handle `id="X"`, `url(#X)` and `href="#X"` in one scan. None of the
    // frozen assets use those byte sequences inside path data or text.
    loop {
        let next = [
            rest.find("id=\"").map(|i| (i, 4)),
            rest.find("url(#").map(|i| (i, 5)),
            rest.find("href=\"#").map(|i| (i, 6)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(i, _)| *i);
        let Some((idx, len)) = next else { break };
        out.push_str(&rest[..idx + len]);
        out.push_str(prefix);
        rest = &rest[idx + len..];
    }
    out.push_str(rest);
    out
}

/// Cheap key -> (source, paint) resolution without parsing any markup, so
/// placements can decide their attributes without re-reading the art.
fn source_of(key: &str) -> Option<(&'static str, Paint)> {
    match key {
        "claude-code" => Some((ASSET_CLAUDE_CODE, Paint::Intrinsic)),
        "codex" => Some((ASSET_CODEX, Paint::Intrinsic)),
        "codebuddy" => Some((ASSET_CODEBUDDY, Paint::Intrinsic)),
        "devin" => Some((ASSET_DEVIN, Paint::Intrinsic)),
        "workbuddy" => Some((ASSET_WORKBUDDY, Paint::Intrinsic)),
        "pi" => Some((ASSET_PI, Paint::Brand("#E48A7A"))),
        "freehand" => Some((ASSET_FREEHAND, Paint::Intrinsic)),
        other => {
            let entry = crate::provider_icons::icon_entry(other)?;
            if !entry.inline {
                return None;
            }
            let paint = catalog_paint(other, entry.default_color);
            Some((entry.content, paint))
        }
    }
}

/// Resolve the brand art for `key` (an agent key or a catalog icon key).
/// Returns `None` for unknown keys, which render as letter circles.
fn brand_icon(key: &str) -> Option<BrandIcon> {
    let (raw, _paint) = source_of(key)?;
    let (view_box, inner) = parse_svg_document(raw)?;
    Some(BrandIcon {
        view_box,
        body: namespace_ids(&strip_comments(&inner), &format!("bi-{key}-")),
        #[cfg(test)]
        paint: _paint,
    })
}

/// Drop XML comments from source art (the OpenCode catalog glyph carries
/// attribution comments): they are dead weight in the output and the strict
/// well-formedness contract forbids them. The frozen assets never use `-->`
/// inside path data.
fn strip_comments(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start..].find("-->") {
            Some(end) => rest = &rest[start + end + 3..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Catalog paint decision: the catalog's own brand color, unless it is nearly
/// black (OpenAI/Grok `#111827` vanish on the dark theme) or the entry leaves
/// color to the caller — those follow the theme instead.
fn catalog_paint(key: &str, default_color: &'static str) -> Paint {
    match key {
        // OpenCode's glyph is monochrome by design.
        "opencode" => Paint::ThemeAdaptive,
        _ => {
            if default_color.is_empty()
                || default_color == "currentColor"
                || color_nearly_black(default_color)
            {
                Paint::ThemeAdaptive
            } else {
                // The color string comes from the frozen audited catalog; the
                // character whitelist is a belt-and-braces check before it is
                // interpolated into markup.
                if default_color.len() <= 40
                    && default_color.bytes().all(|b| {
                        b.is_ascii_alphanumeric()
                            || matches!(b, b'#' | b'(' | b')' | b',' | b'.' | b'%' | b' ')
                    })
                {
                    Paint::Brand(default_color)
                } else {
                    Paint::ThemeAdaptive
                }
            }
        }
    }
}

/// Very dark brand colors vanish on the dark theme (mirrors the logic the
/// admin providers page uses for the same catalog).
fn color_nearly_black(color: &str) -> bool {
    let hex = color.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return false;
    }
    let Ok(r) = u8::from_str_radix(&hex[0..2], 16) else {
        return false;
    };
    let Ok(g) = u8::from_str_radix(&hex[2..4], 16) else {
        return false;
    };
    let Ok(b) = u8::from_str_radix(&hex[4..6], 16) else {
        return false;
    };
    (r as u32 + g as u32 + b as u32) < 140
}

/// Emit every icon used by this render as `<symbol>` definitions, each exactly
/// once. Keys without brand art are skipped — their placements fall back to
/// letter circles.
pub(crate) fn push_icon_symbols(out: &mut String, keys: &[&str]) {
    let mut seen: Vec<&str> = Vec::new();
    for key in keys {
        if seen.contains(key) {
            continue;
        }
        seen.push(key);
        let Some(icon) = brand_icon(key) else {
            continue;
        };
        out.push_str(&format!(
            "<symbol id=\"bi-{}\" viewBox=\"{}\">{}</symbol>",
            xe(key),
            icon.view_box,
            icon.body
        ));
    }
}

/// Push the icon for `key` at position (`x`, `y`), sized `size` px. Keys with
/// brand art reference the symbol emitted by [`push_icon_symbols`]; unknown
/// keys render as a first-letter circle, inline as before.
pub(crate) fn push_icon(out: &mut String, key: &str, x: f64, y: f64, size: f64) {
    if let Some((_, paint)) = source_of(key) {
        let mut attrs = String::new();
        match paint {
            Paint::Brand(color) => {
                attrs.push_str(&format!(" fill=\"currentColor\" color=\"{color}\""));
            }
            Paint::ThemeAdaptive => {
                attrs.push_str(" fill=\"currentColor\" class=\"icc\"");
            }
            Paint::Intrinsic => {}
        }
        out.push_str(&format!(
            "<use href=\"#bi-{}\" x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"{}/>",
            xe(key),
            fmt_num(x),
            fmt_num(y),
            fmt_num(size),
            fmt_num(size),
            attrs
        ));
        return;
    }
    // First-letter circle fallback for unknown keys.
    let scale = size / 16.0;
    out.push_str(&format!(
        "<g transform=\"translate({} {}) scale({})\">",
        fmt_num(x),
        fmt_num(y),
        fmt_num(scale)
    ));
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
    fn brand_keys_resolve_to_symbols() {
        for key in [
            "claude-code",
            "codex",
            "opencode",
            "pi",
            "codebuddy",
            "grok",
            "freehand",
            "devin",
            "workbuddy",
            "claude",
            "openai",
            "deepseek",
        ] {
            let icon = brand_icon(key).unwrap_or_else(|| panic!("{key} should resolve"));
            assert!(!icon.view_box.is_empty(), "{key} viewBox");
            assert!(!icon.body.is_empty(), "{key} body");
        }
    }

    #[test]
    fn ids_are_namespaced_per_brand() {
        let icon = brand_icon("workbuddy").expect("workbuddy art");
        assert!(icon.body.contains("id=\"bi-workbuddy-gradient_0\""));
        assert!(icon.body.contains("url(#bi-workbuddy-gradient_0)"));
        assert!(!icon.body.contains("url(#gradient_0)"));
    }

    #[test]
    fn freehand_ids_are_namespaced() {
        let icon = brand_icon("freehand").expect("freehand art");
        assert!(icon.body.contains("id=\"bi-freehand-b0\""));
        assert!(icon.body.contains("url(#bi-freehand-b8)"));
    }

    #[test]
    fn nearly_black_marks_follow_theme() {
        assert_eq!(brand_icon("openai").unwrap().paint, Paint::ThemeAdaptive);
        assert_eq!(brand_icon("grok").unwrap().paint, Paint::ThemeAdaptive);
        assert_eq!(brand_icon("opencode").unwrap().paint, Paint::ThemeAdaptive);
    }

    #[test]
    fn brand_colored_marks_keep_brand_color() {
        assert_eq!(brand_icon("pi").unwrap().paint, Paint::Brand("#E48A7A"));
        assert!(matches!(
            brand_icon("claude").unwrap().paint,
            Paint::Brand(_)
        ));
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
    fn parse_svg_document_extracts_viewbox_and_inner() {
        let (vb, inner) = parse_svg_document(ASSET_PI).expect("pi parses");
        assert_eq!(vb, "0 0 800 800");
        assert!(inner.contains("<path"));
        assert!(!inner.contains("</svg>"));
    }

    #[test]
    fn num_formatting_trims_point_zero() {
        assert_eq!(fmt_num(10.0), "10");
        assert_eq!(fmt_num(2.5), "2.5");
        assert_eq!(fmt_num(0.75), "0.75");
        assert_eq!(fmt_num(29.55), "29.55");
    }
}
