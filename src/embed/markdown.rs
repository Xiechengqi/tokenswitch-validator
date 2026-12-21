//! Plain-text Markdown rendering of the public matrix, for crawlers and AI
//! agents. Served at `/embed/matrix.md` and linked from `llms.txt`; the same
//! privacy boundary as the SVG renderer applies — it only sees `EmbedInput`,
//! which structurally cannot carry keys, endpoints, model names or notes.

use super::{CellState, EmbedCell, EmbedInput};

/// Render the matrix as a self-describing Markdown document. Machines parse
/// the pipe table; the legend uses fixed vocabulary so a parser never has to
/// guess what a cell value means.
pub fn render_markdown(input: &EmbedInput) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str("# TokenSwitch compatibility matrix\n\n");
    out.push_str(
        "> Live validation status of agent CLI and LLM provider combinations, \
         continuously tested by this TokenSwitch validator instance.\n\n",
    );
    out.push_str(&format!("- Environment: {}\n", md_escape(&input.env_name)));
    out.push_str(&format!(
        "- Evidence as of: {}\n",
        input.generated_at.format("%Y-%m-%d %H:%M UTC")
    ));
    out.push_str(&format!(
        "- Results older than {} days are marked `(stale)` pending revalidation.\n\n",
        input.stale_after_days
    ));

    out.push_str("## Legend\n\n");
    out.push_str("- `pass` — all validation scenarios pass\n");
    out.push_str("- `partial pass` — some validation scenarios pass\n");
    out.push_str("- `fail` — validation scenarios fail\n");
    out.push_str("- `error` — the validation run itself errored\n");
    out.push_str("- `not run` — a target is configured but has never been tested\n");
    out.push_str("- `not configured` — no test target exists for this combination\n");
    out.push_str("- `not supported` — the agent cannot use this provider/protocol combination\n");
    out.push_str("- `(stale)` suffix — the result is older than the revalidation window\n");
    out.push_str("- `(regression)` suffix — the combination did better before; the latest result is worse\n\n");

    out.push_str("## Matrix\n\n");
    if input.columns.is_empty() {
        out.push_str("No providers are published in this environment yet.\n");
        return out;
    }

    // Header row: provider names.
    out.push_str("| Agent");
    for column in &input.columns {
        out.push_str(&format!(" | {}", md_escape(&column.provider_name)));
    }
    out.push_str(" |\n| ---");
    for _ in &input.columns {
        out.push_str(" | ---");
    }
    out.push_str(" |\n");

    let cols = input.columns.len();
    for row in &input.cells {
        let agent = if row.agent_version.trim().is_empty() {
            md_escape(&row.agent_name)
        } else {
            format!(
                "{} {}",
                md_escape(&row.agent_name),
                md_escape(row.agent_version.trim())
            )
        };
        out.push_str(&format!("| {agent}"));
        for c in 0..cols {
            let cell = row
                .cells
                .get(c)
                .cloned()
                .unwrap_or_else(|| EmbedCell::new(CellState::NotConfigured));
            out.push_str(&format!(" | {}", cell_text(&cell)));
        }
        out.push_str(" |\n");
    }
    out
}

/// Cell value using the fixed legend vocabulary. Machines key on the first
/// word; the parenthesized suffixes are optional annotations.
fn cell_text(cell: &EmbedCell) -> String {
    let base = match &cell.state {
        CellState::Stale(inner) => format!("{} (stale)", inner.label()),
        other => other.label(),
    };
    if cell.regression {
        format!("{base} (regression)")
    } else {
        base
    }
}

/// Pipe and newline escaping for Markdown table cells.
fn md_escape(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}
