//! Light/dark palettes and the `<style>` block that applies them.
//!
//! Cell colors follow the §9.8 status table (semantic light base with darker
//! text, never color alone). Dark mode follows §10.3: fills are the same color
//! family's 900 shade at ~35% opacity, text is the 300 shade. All status text
//! colors are chosen with at least 3:1 contrast against their cell background
//! in mind.
//!
//! Colors are applied through generated CSS classes so that `Theme::Auto` can
//! redefine them inside a `prefers-color-scheme` media query without
//! duplicating a single shape. The `<style>` element is not a script and is
//! valid inside `<img>`-embedded SVG.

/// Theme selection for the render (§10.2 `theme` parameter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Light,
    Dark,
    /// Light by default, dark when the viewer's system prefers dark; switched
    /// by an in-SVG `prefers-color-scheme` media query.
    Auto,
}

impl Theme {
    pub fn as_str(&self) -> &'static str {
        match self {
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::Auto => "auto",
        }
    }
}

struct Paint {
    fill: &'static str,
    fill_opacity: Option<&'static str>,
    stroke: &'static str,
    text: &'static str,
}

impl Paint {
    const fn solid(fill: &'static str, stroke: &'static str, text: &'static str) -> Self {
        Paint {
            fill,
            fill_opacity: None,
            stroke,
            text,
        }
    }

    const fn translucent(
        fill: &'static str,
        fill_opacity: &'static str,
        stroke: &'static str,
        text: &'static str,
    ) -> Self {
        Paint {
            fill,
            fill_opacity: Some(fill_opacity),
            stroke,
            text,
        }
    }
}

struct Palette {
    surface: &'static str,
    frame: &'static str,
    title: &'static str,
    muted: &'static str,
    pass: Paint,
    partial: Paint,
    fail: Paint,
    error: Paint,
    not_run: Paint,
    not_configured: Paint,
    not_applicable: Paint,
    na_base: &'static str,
    na_base_opacity: Option<&'static str>,
    na_stripe: &'static str,
    regression: &'static str,
}

/// §9.8 light status colors verbatim.
const LIGHT: Palette = Palette {
    surface: "#FFFFFF",
    frame: "#E2E8F0",
    title: "#0F172A",
    muted: "#64748B",
    pass: Paint::solid("#ECFDF5", "#A7F3D0", "#047857"),
    partial: Paint::solid("#FFFBEB", "#FDE68A", "#B45309"),
    fail: Paint::solid("#FFF1F2", "#FECDD3", "#BE123C"),
    error: Paint::solid("#F1F5F9", "#CBD5E1", "#334155"),
    not_run: Paint::solid("#FFFFFF", "#CBD5E1", "#64748B"),
    not_configured: Paint::solid("#FFFFFF", "#E2E8F0", "#64748B"),
    not_applicable: Paint::solid("#FFFFFF", "#E2E8F0", "#64748B"),
    na_base: "#FFFFFF",
    na_base_opacity: None,
    na_stripe: "#F1F5F9",
    regression: "#E11D48",
};

/// §10.3 dark variant: family-900 fills at ~35% opacity, family-300 text.
const DARK: Palette = Palette {
    surface: "#0F172A",
    frame: "#334155",
    title: "#F1F5F9",
    muted: "#94A3B8",
    pass: Paint::translucent("#064E3B", ".35", "#047857", "#6EE7B7"),
    partial: Paint::translucent("#78350F", ".35", "#B45309", "#FCD34D"),
    fail: Paint::translucent("#881337", ".35", "#BE123C", "#FDA4AF"),
    error: Paint::translucent("#1E293B", ".5", "#475569", "#CBD5E1"),
    not_run: Paint::translucent("#1E293B", ".3", "#475569", "#94A3B8"),
    not_configured: Paint::translucent("#1E293B", ".2", "#334155", "#64748B"),
    not_applicable: Paint::translucent("#1E293B", ".2", "#334155", "#64748B"),
    na_base: "#1E293B",
    na_base_opacity: Some(".3"),
    na_stripe: "#334155",
    regression: "#FB7185",
};

const FONT_CSS: &str = "text{font-family:Inter,ui-sans-serif,system-ui,-apple-system,'Segoe UI','PingFang SC','Microsoft YaHei',sans-serif}";

fn paint_css(key: &str, p: &Paint, out: &mut String) {
    out.push('.');
    out.push_str(key);
    out.push_str("f{fill:");
    out.push_str(p.fill);
    if let Some(op) = p.fill_opacity {
        out.push_str(";fill-opacity:");
        out.push_str(op);
    }
    out.push('}');
    out.push('.');
    out.push_str(key);
    out.push_str("b{stroke:");
    out.push_str(p.stroke);
    out.push('}');
    out.push('.');
    out.push_str(key);
    out.push_str("t{fill:");
    out.push_str(p.text);
    out.push('}');
}

fn palette_css(p: &Palette) -> String {
    let mut out = String::with_capacity(512);
    // `.icc` paints monochrome brand glyphs through currentColor: they track
    // the title color so near-black marks stay visible on the dark theme.
    out.push_str(&format!(
        ".sbg{{fill:{}}}.sfr{{stroke:{}}}.tfg{{fill:{}}}.mfg{{fill:{}}}.rgt{{fill:{}}}.icc{{color:{}}}",
        p.surface, p.frame, p.title, p.muted, p.regression, p.title
    ));
    out.push_str(".napb{fill:");
    out.push_str(p.na_base);
    if let Some(op) = p.na_base_opacity {
        out.push_str(&format!(";fill-opacity:{op}"));
    }
    out.push_str(&format!("}}.naps{{stroke:{}}}", p.na_stripe));
    paint_css("pa", &p.pass, &mut out);
    paint_css("pt", &p.partial, &mut out);
    paint_css("fa", &p.fail, &mut out);
    paint_css("er", &p.error, &mut out);
    paint_css("nr", &p.not_run, &mut out);
    paint_css("nc", &p.not_configured, &mut out);
    paint_css("na", &p.not_applicable, &mut out);
    out
}

/// The `<style>` element for the requested theme. `Auto` emits the light
/// palette as default plus dark overrides in a media query.
pub(crate) fn style_block(theme: Theme) -> String {
    let light = palette_css(&LIGHT);
    match theme {
        Theme::Light => format!("<style type=\"text/css\">{FONT_CSS}{light}</style>"),
        Theme::Dark => format!(
            "<style type=\"text/css\">{FONT_CSS}{}</style>",
            palette_css(&DARK)
        ),
        Theme::Auto => format!(
            "<style type=\"text/css\">{FONT_CSS}{light}@media (prefers-color-scheme:dark){{{}}}</style>",
            palette_css(&DARK)
        ),
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn auto_has_media_query_fixed_themes_do_not() {
        assert!(style_block(Theme::Auto).contains("@media (prefers-color-scheme:dark)"));
        assert!(!style_block(Theme::Light).contains("@media"));
        assert!(!style_block(Theme::Dark).contains("@media"));
    }

    #[test]
    fn dark_uses_translucent_900_fills_and_300_text() {
        let css = style_block(Theme::Dark);
        assert!(css.contains("fill:#064E3B;fill-opacity:.35"));
        assert!(css.contains(".pat{fill:#6EE7B7}"));
    }

    #[test]
    fn css_content_has_no_xml_special_chars() {
        for theme in [Theme::Light, Theme::Dark, Theme::Auto] {
            let css = style_block(theme);
            let inner = css
                .strip_prefix("<style type=\"text/css\">")
                .and_then(|s| s.strip_suffix("</style>"))
                .expect("style wrapper");
            assert!(!inner.contains('<'), "stray < in css content");
            assert!(!inner.contains('&'), "stray & in css content");
        }
    }
}
