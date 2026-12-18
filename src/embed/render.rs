//! Compact matrix SVG renderer.
//!
//! Layout grid (per spec):
//!
//! ```text
//! width  = 10 + 132 + cols*96 + 10
//! height = 10 + 30 (title) + 28 (column header) + rows*24 + 18 (footer) + 10
//! ```
//!
//! Total row count is `1 + agents + 1` (column header + agent rows + footer).
//! Cells are rounded rects with a centered Unicode symbol; stale cells keep
//! their wrapped conclusion's colors but get a dashed border, regressions get
//! a small corner triangle.

use super::icons::{fmt_num, push_icon};
use super::text::{text_width_px, truncate_to_width, xe};
use super::theme::{style_block, Theme};
use super::{host_of, CellState, EmbedCell, EmbedInput};

pub(crate) const MARGIN: u32 = 10;
pub(crate) const TITLE_H: u32 = 30;
pub(crate) const HEADER_H: u32 = 28;
pub(crate) const ROW_H: u32 = 24;
pub(crate) const COL_W: u32 = 96;
pub(crate) const FIRST_COL_W: u32 = 132;
pub(crate) const FOOTER_H: u32 = 18;

/// At most 50 rows x 50 columns are rendered (§10.3); extra input is clamped.
pub(crate) const MAX_ROWS: usize = 50;
pub(crate) const MAX_COLS: usize = 50;

const TITLE_FONT: u32 = 13;
const HEADER_FONT: u32 = 10;
const AGENT_FONT: u32 = 11;
const CELL_FONT: u32 = 12;
const FOOTER_FONT: u32 = 9;

/// Render the full self-contained SVG for one matrix.
pub fn render_matrix(input: &EmbedInput, theme: Theme) -> String {
    let cols = input.columns.len().min(MAX_COLS);
    let rows = input.cells.len().min(MAX_ROWS);
    let width = MARGIN * 2 + FIRST_COL_W + cols as u32 * COL_W;
    let height = MARGIN * 2 + TITLE_H + HEADER_H + rows as u32 * ROW_H + FOOTER_H;

    let mut s = String::with_capacity(4096 + rows * cols * 96);
    s.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\" role=\"img\">"
    ));

    // Accessibility summary (§10.3): one <title> for the whole graphic.
    s.push_str(&format!(
        "<title>{}</title>",
        xe(&summary_line(input, rows, cols))
    ));

    s.push_str(&style_block(theme));
    push_defs(&mut s);

    // Card background and frame.
    s.push_str(&format!(
        "<rect x=\"0.5\" y=\"0.5\" width=\"{}\" height=\"{}\" rx=\"8\" class=\"sbg sfr\" stroke-width=\"1\"/>",
        width - 1,
        height - 1
    ));

    push_title_band(&mut s, input, width);
    push_column_headers(&mut s, input, cols);
    push_rows(&mut s, input, rows, cols);
    push_footer(&mut s, input, rows, width);

    s.push_str("</svg>");
    s
}

/// One-sentence text summary of the matrix for the root `<title>`.
fn summary_line(input: &EmbedInput, rows: usize, cols: usize) -> String {
    let mut pass = 0u32;
    let mut partial = 0u32;
    let mut fail = 0u32;
    let mut error = 0u32;
    let mut stale = 0u32;
    let mut not_run = 0u32;
    let mut not_configured = 0u32;
    let mut not_applicable = 0u32;
    for row in input.cells.iter().take(rows) {
        for c in 0..cols {
            match cell_at(row.cells.get(c)).state {
                CellState::Pass => pass += 1,
                CellState::Partial => partial += 1,
                CellState::Fail => fail += 1,
                CellState::Error => error += 1,
                CellState::Stale(_) => stale += 1,
                CellState::NotRun => not_run += 1,
                CellState::NotConfigured => not_configured += 1,
                CellState::NotApplicable => not_applicable += 1,
            }
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let mut add = |n: u32, label: &str| {
        if n > 0 {
            parts.push(format!("{n} {label}"));
        }
    };
    add(pass, "pass");
    add(partial, "partial pass");
    add(fail, "fail");
    add(error, "error");
    add(stale, "stale");
    add(not_run, "not run");
    add(not_configured, "not configured");
    add(not_applicable, "not applicable");
    let counts = if parts.is_empty() {
        "no results yet".to_string()
    } else {
        parts.join(", ")
    };
    format!(
        "TokenSwitch compatibility matrix - {}: {}. Generated {}, revision {}.",
        input.env_name,
        counts,
        input.generated_at.format("%Y-%m-%d %H:%M UTC"),
        input.revision
    )
}

fn push_defs(s: &mut String) {
    // Diagonal stripe pattern for NotApplicable cells (§9.8). Colors come from
    // the palette classes, so the pattern follows the active theme.
    s.push_str(concat!(
        "<defs>",
        "<pattern id=\"na-stripes\" width=\"6\" height=\"6\" patternUnits=\"userSpaceOnUse\" patternTransform=\"rotate(45)\">",
        "<rect width=\"6\" height=\"6\" class=\"napb\"/>",
        "<line x1=\"0\" y1=\"0\" x2=\"0\" y2=\"6\" class=\"naps\" stroke-width=\"2\"/>",
        "</pattern>",
        "</defs>"
    ));
}

fn push_title_band(s: &mut String, input: &EmbedInput, width: u32) {
    let baseline = MARGIN as f64 + TITLE_H as f64 / 2.0 + TITLE_FONT as f64 * 0.35;
    let brand = "TokenSwitch";
    let x0 = MARGIN + 4;
    s.push_str(&format!(
        "<text x=\"{x0}\" y=\"{}\" font-size=\"{TITLE_FONT}\" class=\"mfg\">{brand}</text>",
        fmt_num(baseline)
    ));
    let env_x = x0 + text_width_px(brand, TITLE_FONT) + 6;
    let avail = width.saturating_sub(env_x + MARGIN + 2);
    let (shown, truncated) = truncate_to_width(&input.env_name, TITLE_FONT, avail);
    s.push_str(&format!(
        "<text x=\"{env_x}\" y=\"{}\" font-size=\"{TITLE_FONT}\" font-weight=\"600\" class=\"tfg\">",
        fmt_num(baseline)
    ));
    if truncated {
        s.push_str(&format!("<title>{}</title>", xe(&input.env_name)));
    }
    s.push_str(&xe(&shown));
    s.push_str("</text>");
}

fn push_column_headers(s: &mut String, input: &EmbedInput, cols: usize) {
    let band_y = MARGIN + TITLE_H;
    let center_y = band_y as f64 + HEADER_H as f64 / 2.0;
    let baseline = center_y + HEADER_FONT as f64 * 0.35;
    let icon_size = 12.0;
    let gap = 4u32;
    // Horizontal padding inside one column box.
    let pad = 5u32;
    let max_text = COL_W.saturating_sub(pad * 2 + icon_size as u32 + gap);

    for (c, col) in input.columns.iter().take(cols).enumerate() {
        let col_x = MARGIN + FIRST_COL_W + c as u32 * COL_W;
        let center_x = col_x as f64 + COL_W as f64 / 2.0;
        let (shown, truncated) = truncate_to_width(&col.provider_name, HEADER_FONT, max_text);
        let text_w = text_width_px(&shown, HEADER_FONT);
        let group_w = icon_size as u32 + gap + text_w;
        let gx = center_x - group_w as f64 / 2.0;
        push_icon(
            s,
            &col.provider_icon,
            gx,
            center_y - icon_size / 2.0,
            icon_size,
        );
        let tx = gx + icon_size + gap as f64;
        s.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" font-size=\"{HEADER_FONT}\" class=\"tfg\">",
            fmt_num(tx),
            fmt_num(baseline)
        ));
        if truncated {
            s.push_str(&format!("<title>{}</title>", xe(&col.provider_name)));
        }
        s.push_str(&xe(&shown));
        s.push_str("</text>");
    }
}

fn push_rows(s: &mut String, input: &EmbedInput, rows: usize, cols: usize) {
    let rows_y = MARGIN + TITLE_H + HEADER_H;
    for (r, row) in input.cells.iter().take(rows).enumerate() {
        let row_y = rows_y + r as u32 * ROW_H;
        let center_y = row_y as f64 + ROW_H as f64 / 2.0;

        // Row header: 16px icon + agent name.
        push_icon(
            s,
            &row.agent_icon,
            (MARGIN + 6) as f64,
            center_y - 8.0,
            16.0,
        );
        let text_x = MARGIN + 6 + 16 + 6;
        let max_text = FIRST_COL_W.saturating_sub(6 + 16 + 6 + 6);
        let (shown, truncated) = truncate_to_width(&row.agent_name, AGENT_FONT, max_text);
        let baseline = center_y + AGENT_FONT as f64 * 0.35;
        s.push_str(&format!(
            "<text x=\"{text_x}\" y=\"{}\" font-size=\"{AGENT_FONT}\" font-weight=\"600\" class=\"tfg\">",
            fmt_num(baseline)
        ));
        if truncated {
            s.push_str(&format!("<title>{}</title>", xe(&row.agent_name)));
        }
        s.push_str(&xe(&shown));
        s.push_str("</text>");

        for c in 0..cols {
            let col = &input.columns[c];
            let cell = cell_at(row.cells.get(c));
            let col_x = MARGIN + FIRST_COL_W + c as u32 * COL_W;
            push_cell(s, cell, &row.agent_name, &col.provider_name, col_x, row_y);
        }
    }
}

fn cell_at(cell: Option<&EmbedCell>) -> EmbedCell {
    cell.cloned()
        .unwrap_or_else(|| EmbedCell::new(CellState::NotConfigured))
}

fn push_cell(s: &mut String, cell: EmbedCell, agent: &str, provider: &str, col_x: u32, row_y: u32) {
    let rx = col_x + 3;
    let ry = row_y + 2;
    let rw = COL_W - 6;
    let rh = ROW_H - 4;
    let key = cell.state.paint_key();

    let mut label = format!("{agent} × {provider}: {}", cell.state.label());
    if cell.regression {
        label.push_str(", regression");
    }

    s.push_str("<g>");
    s.push_str(&format!("<title>{}</title>", xe(&label)));

    // Cell body. NotApplicable paints its fill through the stripe pattern
    // (a paint-server attribute, since a fill class would override it); all
    // other states combine their fill and stroke classes in one attribute.
    let dashed = cell.state.is_stale() || matches!(cell.state, CellState::NotRun);
    s.push_str(&format!(
        "<rect x=\"{rx}\" y=\"{ry}\" width=\"{rw}\" height=\"{rh}\" rx=\"5\""
    ));
    if key == "na" {
        s.push_str(" fill=\"url(#na-stripes)\" class=\"nab\"");
    } else {
        s.push_str(&format!(" class=\"{key}f {key}b\""));
    }
    s.push_str(" stroke-width=\"1\"");
    if dashed {
        s.push_str(" stroke-dasharray=\"3 2\"");
    }
    s.push_str("/>");

    // Centered state symbol.
    let cx = rx as f64 + rw as f64 / 2.0;
    let baseline = ry as f64 + rh as f64 / 2.0 + CELL_FONT as f64 * 0.35;
    s.push_str(&format!(
        "<text x=\"{}\" y=\"{}\" text-anchor=\"middle\" font-size=\"{CELL_FONT}\" class=\"{key}t\">{}</text>",
        fmt_num(cx),
        fmt_num(baseline),
        cell.state.symbol()
    ));

    // Regression corner triangle.
    if cell.regression {
        let x1 = rx + rw - 1;
        let y1 = ry + 1;
        s.push_str(&format!(
            "<path d=\"M{} {} L{} {} L{} {} Z\" class=\"rgt\"/>",
            x1 - 8,
            y1,
            x1,
            y1,
            x1,
            y1 + 8
        ));
    }

    s.push_str("</g>");
}

fn push_footer(s: &mut String, input: &EmbedInput, rows: usize, width: u32) {
    let footer_y = MARGIN + TITLE_H + HEADER_H + rows as u32 * ROW_H;
    let baseline = footer_y as f64 + FOOTER_H as f64 / 2.0 + FOOTER_FONT as f64 * 0.35;
    let left = format!(
        "{} · rev {} · {} fresh · {} stale",
        input.generated_at.format("%Y-%m-%d %H:%M UTC"),
        input.revision,
        input.fresh_count,
        input.stale_count
    );
    let x0 = MARGIN + 4;
    s.push_str(&format!(
        "<text x=\"{x0}\" y=\"{}\" font-size=\"{FOOTER_FONT}\" class=\"mfg\">{}</text>",
        fmt_num(baseline),
        xe(&left)
    ));

    // Host only, never the path (§10.5).
    let host = host_of(&input.public_base_url);
    if !host.is_empty() {
        let left_w = text_width_px(&left, FOOTER_FONT);
        let avail = width
            .saturating_sub(x0 + left_w + 12 + MARGIN + 4)
            .min(width / 2);
        let (shown, truncated) = truncate_to_width(&host, FOOTER_FONT, avail);
        // In very narrow matrices even the ellipsis may not fit; drop the
        // host rather than overflow into the freshness summary.
        if text_width_px(&shown, FOOTER_FONT) <= avail && !shown.is_empty() {
            let end_x = width - MARGIN - 4;
            s.push_str(&format!(
                "<text x=\"{end_x}\" y=\"{}\" text-anchor=\"end\" font-size=\"{FOOTER_FONT}\" class=\"mfg\">",
                fmt_num(baseline)
            ));
            if truncated {
                s.push_str(&format!("<title>{}</title>", xe(&host)));
            }
            s.push_str(&xe(&shown));
            s.push_str("</text>");
        }
    }
}
