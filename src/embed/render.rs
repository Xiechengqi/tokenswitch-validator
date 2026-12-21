//! Compact matrix SVG renderer.
//!
//! Layout grid (per spec):
//!
//! ```text
//! width  = 10 + 132 + sum(col widths, auto-fitted to their headers) + 10
//! height = 10 + 30 (title) + 28 (column header) + rows*32 + 18 (footer) + 10
//!
//! The footer line carries the evidence timestamp on the left and the legend
//! on the right. The legend decodes every cell symbol that actually appears
//! in the matrix (plus the stale dashed border and regression triangle
//! marks), right-aligned; trailing entries drop when space runs out.
//! ```
//!
//! Total row count is `1 + agents + 1` (column header + agent rows + footer).
//! Cells are rounded rects with a centered Unicode symbol; stale cells keep
//! their wrapped conclusion's colors but get a dashed border, regressions get
//! a small corner triangle.

use super::icons::{fmt_num, push_icon, push_icon_symbols};
use super::text::{text_width_px, truncate_to_width, xe};
use super::theme::{style_block, Theme};
use super::{CellState, EmbedCell, EmbedInput};

pub(crate) const MARGIN: u32 = 10;
pub(crate) const TITLE_H: u32 = 30;
pub(crate) const HEADER_H: u32 = 28;
pub(crate) const ROW_H: u32 = 32;
/// Minimum provider column width. Columns auto-fit their header text:
/// each column grows so the provider name renders in full (spreadsheet-style
/// auto-fit), capped at `MAX_COL_W` where truncation finally kicks in.
pub(crate) const COL_W: u32 = 96;
pub(crate) const MAX_COL_W: u32 = 200;
/// Horizontal padding inside one column box.
pub(crate) const COL_PAD: u32 = 5;
const HEADER_ICON: u32 = 12;
const HEADER_GAP: u32 = 4;
pub(crate) const FIRST_COL_W: u32 = 132;
pub(crate) const FOOTER_H: u32 = 18;

/// At most 50 rows x 50 columns are rendered (§10.3); extra input is clamped.
pub(crate) const MAX_ROWS: usize = 50;
pub(crate) const MAX_COLS: usize = 50;

const TITLE_FONT: u32 = 13;
const HEADER_FONT: u32 = 10;
const AGENT_FONT: u32 = 11;
const VERSION_FONT: u32 = 9;
const CELL_FONT: u32 = 12;
const FOOTER_FONT: u32 = 9;

/// Render the full self-contained SVG for one matrix.
pub fn render_matrix(input: &EmbedInput, theme: Theme) -> String {
    let cols = input.columns.len().min(MAX_COLS);
    let rows = input.cells.len().min(MAX_ROWS);
    let col_widths = column_widths(input, cols);
    let mut col_xs = Vec::with_capacity(cols);
    {
        let mut x = MARGIN + FIRST_COL_W;
        for w in &col_widths {
            col_xs.push(x);
            x += w;
        }
    }
    let width = MARGIN + FIRST_COL_W + col_widths.iter().sum::<u32>() + MARGIN;
    let legend = collect_legend(input, rows, cols);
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
    let mut icon_keys: Vec<&str> = Vec::new();
    for col in input.columns.iter().take(cols) {
        icon_keys.push(&col.provider_icon);
    }
    for row in input.cells.iter().take(rows) {
        icon_keys.push(&row.agent_icon);
    }
    push_defs(&mut s, &icon_keys);

    // Card background and frame.
    s.push_str(&format!(
        "<rect x=\"0.5\" y=\"0.5\" width=\"{}\" height=\"{}\" rx=\"8\" class=\"sbg sfr\" stroke-width=\"1\"/>",
        width - 1,
        height - 1
    ));

    push_title_band(&mut s, input, width);
    push_column_headers(&mut s, input, cols, &col_xs, &col_widths);
    push_rows(&mut s, input, rows, cols, &col_xs, &col_widths);
    push_footer(&mut s, input, rows, width, &legend);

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
    add(not_applicable, "not supported");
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

fn push_defs(s: &mut String, icon_keys: &[&str]) {
    // Diagonal stripe pattern for NotApplicable cells (§9.8). Colors come from
    // the palette classes, so the pattern follows the active theme. Brand art
    // used anywhere in the matrix is inlined once as symbols.
    s.push_str(concat!(
        "<defs>",
        "<pattern id=\"na-stripes\" width=\"6\" height=\"6\" patternUnits=\"userSpaceOnUse\" patternTransform=\"rotate(45)\">",
        "<rect width=\"6\" height=\"6\" class=\"napb\"/>",
        "<line x1=\"0\" y1=\"0\" x2=\"0\" y2=\"6\" class=\"naps\" stroke-width=\"2\"/>",
        "</pattern>"
    ));
    push_icon_symbols(s, icon_keys);
    s.push_str("</defs>");
}

fn push_title_band(s: &mut String, _input: &EmbedInput, _width: u32) {
    // Just the service brand: the embed is a generic artifact and carries no
    // environment title.
    let baseline = MARGIN as f64 + TITLE_H as f64 / 2.0 + TITLE_FONT as f64 * 0.35;
    let brand = "TokenSwitch";
    let x0 = MARGIN + 4;
    s.push_str(&format!(
        "<text x=\"{x0}\" y=\"{}\" font-size=\"{TITLE_FONT}\" font-weight=\"600\" class=\"tfg\">{brand}</text>",
        fmt_num(baseline)
    ));
}

/// Auto-fit width of each rendered column: room for the icon, the gap and
/// the full provider name, clamped to `[COL_W, MAX_COL_W]`.
fn column_widths(input: &EmbedInput, cols: usize) -> Vec<u32> {
    input
        .columns
        .iter()
        .take(cols)
        .map(|col| {
            let need = COL_PAD * 2
                + HEADER_ICON
                + HEADER_GAP
                + text_width_px(&col.provider_name, HEADER_FONT);
            need.clamp(COL_W, MAX_COL_W)
        })
        .collect()
}

fn push_column_headers(
    s: &mut String,
    input: &EmbedInput,
    cols: usize,
    col_xs: &[u32],
    col_widths: &[u32],
) {
    let band_y = MARGIN + TITLE_H;
    let center_y = band_y as f64 + HEADER_H as f64 / 2.0;
    let baseline = center_y + HEADER_FONT as f64 * 0.35;
    let icon_size = HEADER_ICON as f64;

    for (c, col) in input.columns.iter().take(cols).enumerate() {
        let col_x = col_xs[c];
        let col_w = col_widths[c];
        let max_text = col_w.saturating_sub(COL_PAD * 2 + HEADER_ICON + HEADER_GAP);
        let center_x = col_x as f64 + col_w as f64 / 2.0;
        let (shown, truncated) = truncate_to_width(&col.provider_name, HEADER_FONT, max_text);
        let text_w = text_width_px(&shown, HEADER_FONT);
        let group_w = HEADER_ICON + HEADER_GAP + text_w;
        let gx = center_x - group_w as f64 / 2.0;
        push_icon(
            s,
            &col.provider_icon,
            gx,
            center_y - icon_size / 2.0,
            icon_size,
        );
        let tx = gx + icon_size + HEADER_GAP as f64;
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

fn push_rows(
    s: &mut String,
    input: &EmbedInput,
    rows: usize,
    cols: usize,
    col_xs: &[u32],
    col_widths: &[u32],
) {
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
        // Two-line row header: name sits on the upper line; the scanned CLI
        // version (when known) goes below it in small light type.
        let name_baseline = row_y as f64 + 14.0;
        s.push_str(&format!(
            "<text x=\"{text_x}\" y=\"{}\" font-size=\"{AGENT_FONT}\" font-weight=\"600\" class=\"tfg\">",
            fmt_num(name_baseline)
        ));
        if truncated {
            s.push_str(&format!("<title>{}</title>", xe(&row.agent_name)));
        }
        s.push_str(&xe(&shown));
        s.push_str("</text>");

        let version = row.agent_version.trim();
        if !version.is_empty() {
            let (vshown, vtruncated) = truncate_to_width(version, VERSION_FONT, max_text);
            let version_baseline = row_y as f64 + 25.0;
            s.push_str(&format!(
                "<text x=\"{text_x}\" y=\"{}\" font-size=\"{VERSION_FONT}\" class=\"mfg\">",
                fmt_num(version_baseline)
            ));
            if vtruncated {
                s.push_str(&format!("<title>{}</title>", xe(version)));
            }
            s.push_str(&xe(&vshown));
            s.push_str("</text>");
        }

        for c in 0..cols {
            let col = &input.columns[c];
            let cell = cell_at(row.cells.get(c));
            push_cell(
                s,
                cell,
                &row.agent_name,
                &col.provider_name,
                col_xs[c],
                col_widths[c],
                row_y,
            );
        }
    }
}

fn cell_at(cell: Option<&EmbedCell>) -> EmbedCell {
    cell.cloned()
        .unwrap_or_else(|| EmbedCell::new(CellState::NotConfigured))
}

fn push_cell(
    s: &mut String,
    cell: EmbedCell,
    agent: &str,
    provider: &str,
    col_x: u32,
    col_w: u32,
    row_y: u32,
) {
    let rx = col_x + 3;
    let ry = row_y + 2;
    let rw = col_w - 6;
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

/// One legend entry: either a colored cell symbol with a label, or the
/// stale/regression decoration swatches.
enum LegendItem {
    Symbol {
        class: &'static str,
        ch: char,
        label: &'static str,
    },
    Stale,
    Regression,
}

impl LegendItem {
    /// Estimated horizontal footprint without the inter-item gap.
    fn width(&self) -> u32 {
        match self {
            LegendItem::Symbol { label, .. } => 6 + 4 + text_width_px(label, FOOTER_FONT),
            LegendItem::Stale => 14 + 4 + text_width_px("stale", FOOTER_FONT),
            LegendItem::Regression => 8 + 4 + text_width_px("regression", FOOTER_FONT),
        }
    }
}

/// Collect the decode entries for every mark that actually appears in this
/// matrix, in a fixed explanatory order. Symbols that never appear are not
/// explained; an all-empty matrix gets no legend at all.
fn collect_legend(input: &EmbedInput, rows: usize, cols: usize) -> Vec<LegendItem> {
    let mut present = [false; 7];
    let mut has_stale = false;
    let mut has_regression = false;
    for row in input.cells.iter().take(rows) {
        for c in 0..cols {
            let cell = cell_at(row.cells.get(c));
            let idx = match cell.state.paint_key() {
                "pa" => 0,
                "pt" => 1,
                "fa" => 2,
                "er" => 3,
                "nr" => 4,
                "nc" => 5,
                _ => 6,
            };
            present[idx] = true;
            if cell.state.is_stale() {
                has_stale = true;
            }
            if cell.regression {
                has_regression = true;
            }
        }
    }
    let mut items = Vec::new();
    let symbols = [
        ("pat", '✓', "pass", 0usize),
        ("ptt", '◐', "partial", 1),
        ("fat", '✗', "fail", 2),
        ("ert", '!', "error", 3),
        ("nrt", '·', "not run", 4),
        ("nct", '—', "not configured", 5),
        ("nat", '⊘', "not supported", 6),
    ];
    for (class, ch, label, idx) in symbols {
        if present[idx] {
            items.push(LegendItem::Symbol { class, ch, label });
        }
    }
    if has_stale {
        items.push(LegendItem::Stale);
    }
    if has_regression {
        items.push(LegendItem::Regression);
    }
    items
}

/// Total width of the leading `count` legend items including inter-item gaps.
fn legend_span(items: &[LegendItem], count: usize) -> f64 {
    let mut w = 0.0;
    for item in items.iter().take(count) {
        w += item.width() as f64 + 12.0;
    }
    if w > 0.0 {
        w -= 12.0;
    }
    w
}

/// Draw legend items left-to-right starting at `x`, vertically centered on
/// the footer line. Items are pre-fitted by the caller; nothing is clipped.
fn push_legend(s: &mut String, items: &[LegendItem], count: usize, mut x: f64, center_y: f64) {
    let baseline = center_y + FOOTER_FONT as f64 * 0.35;
    for item in items.iter().take(count) {
        let item_w = item.width() as f64;
        match item {
            LegendItem::Symbol { class, ch, label } => {
                s.push_str(&format!(
                    "<text x=\"{}\" y=\"{}\" font-size=\"{FOOTER_FONT}\" font-weight=\"600\" class=\"{class}\">{ch}</text>",
                    fmt_num(x),
                    fmt_num(baseline)
                ));
                s.push_str(&format!(
                    "<text x=\"{}\" y=\"{}\" font-size=\"{FOOTER_FONT}\" class=\"mfg\">{}</text>",
                    fmt_num(x + 10.0),
                    fmt_num(baseline),
                    label
                ));
            }
            LegendItem::Stale => {
                let ry = center_y - 4.0;
                s.push_str(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"14\" height=\"8\" rx=\"2\" class=\"ncf ncb\" stroke-width=\"1\" stroke-dasharray=\"2 2\"/>",
                    fmt_num(x),
                    fmt_num(ry)
                ));
                s.push_str(&format!(
                    "<text x=\"{}\" y=\"{}\" font-size=\"{FOOTER_FONT}\" class=\"mfg\">stale</text>",
                    fmt_num(x + 18.0),
                    fmt_num(baseline)
                ));
            }
            LegendItem::Regression => {
                let y1 = center_y - 4.0;
                s.push_str(&format!(
                    "<path d=\"M{} {} L{} {} L{} {} Z\" class=\"rgt\"/>",
                    fmt_num(x),
                    fmt_num(y1),
                    fmt_num(x + 8.0),
                    fmt_num(y1),
                    fmt_num(x + 8.0),
                    fmt_num(y1 + 8.0)
                ));
                s.push_str(&format!(
                    "<text x=\"{}\" y=\"{}\" font-size=\"{FOOTER_FONT}\" class=\"mfg\">regression</text>",
                    fmt_num(x + 12.0),
                    fmt_num(baseline)
                ));
            }
        }
        x += item_w + 12.0;
    }
}

fn push_footer(s: &mut String, input: &EmbedInput, rows: usize, width: u32, legend: &[LegendItem]) {
    let footer_y = MARGIN + TITLE_H + HEADER_H + rows as u32 * ROW_H;
    let center_y = footer_y as f64 + FOOTER_H as f64 / 2.0;
    let baseline = center_y + FOOTER_FONT as f64 * 0.35;
    // Just the evidence timestamp on the left: the revision is a cache-
    // invalidation detail, the freshness counts duplicate what the cells and
    // legend already say, and the service host adds no viewer value.
    let left = input.generated_at.format("%Y-%m-%d %H:%M UTC").to_string();
    let x0 = MARGIN + 4;
    s.push_str(&format!(
        "<text x=\"{x0}\" y=\"{}\" font-size=\"{FOOTER_FONT}\" class=\"mfg\">{}</text>",
        fmt_num(baseline),
        xe(&left)
    ));

    // Legend right-aligned on the same line. It yields as many trailing
    // entries as needed to never crowd the timestamp; cell tooltips still
    // explain everything when space is tight.
    let right_edge = (width - MARGIN - 4) as f64;
    let timestamp_end = x0 as f64 + text_width_px(&left, FOOTER_FONT) as f64 + 14.0;
    let mut count = legend.len();
    while count > 0 && right_edge - legend_span(legend, count) < timestamp_end {
        count -= 1;
    }
    if count > 0 {
        let start_x = right_edge - legend_span(legend, count);
        push_legend(s, legend, count, start_x, center_y);
    }
}
