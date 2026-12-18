//! SVG rendering for the public compatibility matrix embed (PLAN §10.2/§10.3/§10.5, S1.15).
//!
//! This module is a pure, self-contained renderer: it takes plain data structs
//! (`EmbedInput`) and produces a complete, self-contained SVG string suitable
//! for `<img>` embedding and GitHub's camo proxy:
//!
//! - no scripts, no external references, no XML comments;
//! - all dynamic text is XML-escaped;
//! - width/height are computed exactly, with a matching `viewBox`;
//! - light/dark palettes, `Theme::Auto` switches via `prefers-color-scheme`.
//!
//! The public-information boundary of §10.5 is enforced structurally: the input
//! types simply have no fields for base URLs of providers, keys, tokens, model
//! names, command lines or notes, so they can never leak into the output. The
//! only URL-ish field is `public_base_url`, of which just the host part (no
//! path) is rendered in the footer.

use chrono::{DateTime, Utc};
use sha2::Digest;

mod icons;
mod render;
mod text;
mod theme;

pub use render::render_matrix;
pub use theme::Theme;

/// Renderer version, mixed into ETags so output changes invalidate caches.
pub const RENDERER_VERSION: &str = "embed-matrix-v1";

/// Top-level input for one matrix render. Pure data, easy to build in tests.
///
/// The integration layer (S1.16) is responsible for adapting store state into
/// this struct, including pre-computing per-cell staleness (`CellState::Stale`)
/// and the fresh/stale counters.
#[derive(Debug, Clone)]
pub struct EmbedInput {
    /// Public title of the environment, e.g. "测试环境".
    pub env_name: String,
    /// Provider columns, in display order.
    pub columns: Vec<EmbedColumn>,
    /// One row per agent. `cells` is indexed parallel to `columns`; short rows
    /// are padded with `NotConfigured`, extra cells are ignored.
    pub cells: Vec<EmbedRow>,
    /// Generation time, rendered in the footer as an absolute UTC time.
    pub generated_at: DateTime<Utc>,
    /// Public revision of the environment (§10.4); rendered in the footer and
    /// mixed into ETags.
    pub revision: u64,
    /// Number of fresh cells, shown in the footer freshness summary.
    pub fresh_count: u32,
    /// Number of stale cells, shown in the footer freshness summary.
    pub stale_count: u32,
    /// Public base URL of the service. Only the host (no path, no credentials)
    /// is ever rendered.
    pub public_base_url: String,
    /// Staleness threshold in days. Not directly rendered; mixed into the ETag
    /// by `etag_for_input` because it influences when cells flip to stale.
    pub stale_after_days: u32,
}

/// One provider column of the matrix.
#[derive(Debug, Clone)]
pub struct EmbedColumn {
    pub provider_name: String,
    /// Icon key, see `icons` (e.g. "devin", "codebuddy"). Unknown keys render
    /// as a first-letter circle.
    pub provider_icon: String,
}

/// One agent row of the matrix.
#[derive(Debug, Clone)]
pub struct EmbedRow {
    pub agent_name: String,
    /// Icon key, see `icons` (e.g. "claude-code", "codex"). Unknown keys render
    /// as a first-letter circle.
    pub agent_icon: String,
    /// Cell states, indexed parallel to `EmbedInput::columns`.
    pub cells: Vec<EmbedCell>,
}

/// One matrix cell: a state plus an orthogonal regression flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedCell {
    pub state: CellState,
    /// Regression marker: rendered as a small corner badge regardless of state.
    pub regression: bool,
}

impl EmbedCell {
    pub fn new(state: CellState) -> Self {
        EmbedCell {
            state,
            regression: false,
        }
    }

    pub fn regression(state: CellState) -> Self {
        EmbedCell {
            state,
            regression: true,
        }
    }
}

/// Public conclusion of one cell (§10.5 whitelists state, staleness and the
/// regression flag, nothing else).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellState {
    Pass,
    Partial,
    Fail,
    /// The runner could not judge the outcome ("无法判定").
    Error,
    /// The cell's result is older than the staleness threshold. Wraps the
    /// underlying conclusion, whose symbol and colors it keeps; the stale
    /// marking itself is a dashed border.
    Stale(Box<CellState>),
    NotRun,
    NotConfigured,
    NotApplicable,
}

impl CellState {
    /// Unicode symbol drawn in the cell (compact layout draws only color
    /// blocks and symbols, §10.2 `layout=compact`).
    ///
    /// The spec set is ✓ ◐ ✗ ! · — ⊘ (∅ spare/reserved).
    pub fn symbol(&self) -> char {
        match self {
            CellState::Pass => '✓',
            CellState::Partial => '◐',
            CellState::Fail => '✗',
            CellState::Error => '!',
            CellState::Stale(inner) => inner.symbol(),
            CellState::NotRun => '·',
            CellState::NotConfigured => '—',
            CellState::NotApplicable => '⊘',
        }
    }

    /// English label used in tooltips and the accessibility summary.
    pub fn label(&self) -> String {
        match self {
            CellState::Pass => "pass".to_string(),
            CellState::Partial => "partial pass".to_string(),
            CellState::Fail => "fail".to_string(),
            CellState::Error => "error".to_string(),
            CellState::Stale(inner) => format!("stale, was {}", inner.label()),
            CellState::NotRun => "not run".to_string(),
            CellState::NotConfigured => "not configured".to_string(),
            CellState::NotApplicable => "not applicable".to_string(),
        }
    }

    /// Whether the cell is stale-marked (dashed border).
    pub fn is_stale(&self) -> bool {
        matches!(self, CellState::Stale(_))
    }

    /// Palette key for the underlying conclusion.
    pub(crate) fn paint_key(&self) -> &'static str {
        match self {
            CellState::Pass => "pa",
            CellState::Partial => "pt",
            CellState::Fail => "fa",
            CellState::Error => "er",
            CellState::Stale(inner) => inner.paint_key(),
            CellState::NotRun => "nr",
            CellState::NotConfigured => "nc",
            CellState::NotApplicable => "na",
        }
    }
}

/// Weak ETag helper (§10.4). Stable for identical inputs; mixes in the
/// renderer version so renderer upgrades invalidate caches.
///
/// `extra_hash_inputs` let the caller fold in anything else that influences
/// the output but is not covered by `revision` — the day (stale marking flips
/// at day boundaries), the staleness threshold, request parameters. Inputs are
/// length-prefixed before hashing to avoid concatenation ambiguity.
pub fn etag_for(revision: u64, theme: Theme, extra_hash_inputs: &[&str]) -> String {
    let mut h = sha2::Sha256::new();
    h.update(RENDERER_VERSION.as_bytes());
    h.update([0]);
    h.update(revision.to_string().as_bytes());
    h.update([0]);
    h.update(theme.as_str().as_bytes());
    for extra in extra_hash_inputs {
        h.update([0]);
        h.update((extra.len() as u64).to_be_bytes());
        h.update(extra.as_bytes());
    }
    let digest = h.finalize();
    let mut hex = String::with_capacity(24);
    for byte in &digest[..12] {
        hex.push(char::from_digit((byte >> 4) as u32, 16).unwrap());
        hex.push(char::from_digit((byte & 0xf) as u32, 16).unwrap());
    }
    format!("W/\"{}\"", hex)
}

/// ETag covering everything this renderer draws from an `EmbedInput` beyond
/// the revision: the day (staleness flips at midnight UTC), the staleness
/// threshold, the host shown in the footer and the environment title.
pub fn etag_for_input(input: &EmbedInput, theme: Theme) -> String {
    let day = input.generated_at.format("%Y-%m-%d").to_string();
    let stale_after = input.stale_after_days.to_string();
    etag_for(
        input.revision,
        theme,
        &[
            day.as_str(),
            stale_after.as_str(),
            input.public_base_url.as_str(),
            input.env_name.as_str(),
        ],
    )
}

/// Extract the host part of a URL-ish string: strips any scheme and userinfo,
/// drops everything from the first `/` (the path), keeps the port if present.
pub(crate) fn host_of(base_url: &str) -> String {
    let mut s = base_url.trim();
    if let Some(idx) = s.find("://") {
        s = &s[idx + 3..];
    }
    // strip userinfo
    if let Some(idx) = s.rfind('@') {
        // only treat as userinfo when no '/' precedes it
        let slash = s.find('/').unwrap_or(usize::MAX);
        if idx < slash {
            s = &s[idx + 1..];
        }
    }
    let end = s.find('/').unwrap_or(s.len());
    let host = s[..end].trim();
    if host.is_empty() {
        // fall back to the raw input trimmed at whitespace, never the path
        base_url.split_whitespace().next().unwrap_or("").to_string()
    } else {
        host.to_string()
    }
}

#[cfg(test)]
mod tests;
