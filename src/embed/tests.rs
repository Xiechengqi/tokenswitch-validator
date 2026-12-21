//! Integration tests for the embed renderer: well-formedness, safety
//! invariants, layout math and ETag behavior.

use super::*;
use chrono::TimeZone;

fn sample_input() -> EmbedInput {
    EmbedInput {
        env_name: "测试环境".to_string(),
        columns: vec![
            EmbedColumn {
                provider_name: "Devin".to_string(),
                provider_icon: "devin".to_string(),
            },
            EmbedColumn {
                provider_name: "CodeBuddy".to_string(),
                provider_icon: "codebuddy".to_string(),
            },
            EmbedColumn {
                provider_name: "OpenCode Zen".to_string(),
                provider_icon: "opencode".to_string(),
            },
        ],
        cells: vec![
            EmbedRow {
                agent_name: "Claude Code".to_string(),
                agent_icon: "claude-code".to_string(),
                agent_version: "2.1.0".to_string(),
                cells: vec![
                    EmbedCell::new(CellState::Pass),
                    EmbedCell::new(CellState::Partial),
                    EmbedCell::regression(CellState::Fail),
                ],
            },
            EmbedRow {
                agent_name: "Codex".to_string(),
                agent_icon: "codex".to_string(),
                agent_version: "2.1.0".to_string(),
                cells: vec![
                    EmbedCell::new(CellState::Stale(Box::new(CellState::Pass))),
                    EmbedCell::new(CellState::Error),
                    EmbedCell::new(CellState::NotRun),
                ],
            },
            EmbedRow {
                agent_name: "π Agent".to_string(),
                agent_icon: "pi".to_string(),
                agent_version: "2.1.0".to_string(),
                cells: vec![
                    EmbedCell::new(CellState::NotConfigured),
                    EmbedCell::regression(CellState::Stale(Box::new(CellState::Partial))),
                    EmbedCell::new(CellState::NotApplicable),
                ],
            },
        ],
        generated_at: Utc.with_ymd_and_hms(2026, 12, 17, 20, 5, 0).unwrap(),
        revision: 12,
        stale_after_days: 30,
    }
}

// ---------------------------------------------------------------------------
// Minimal hand-rolled XML well-formedness checker. Not a full parser, but it
// verifies: single root, balanced tags, double-quoted attributes, no comments
// or processing instructions, no raw `<`/`&` in text or attribute values.
// ---------------------------------------------------------------------------

fn check_entity(s: &str, pos: &mut usize) -> Result<(), String> {
    debug_assert_eq!(s.as_bytes()[*pos], b'&');
    let rest = &s[*pos..];
    let end = rest.find(';').ok_or("unterminated entity reference")?;
    if end > 10 {
        return Err(format!("entity too long: {}", &rest[..end]));
    }
    let body = &rest[1..end];
    let ok = matches!(body, "amp" | "lt" | "gt" | "quot" | "apos")
        || (body.len() > 1
            && body.starts_with('#')
            && body[1..].chars().all(|c| c.is_ascii_digit()))
        || (body.len() > 2
            && body.starts_with("#x")
            && body[2..].chars().all(|c| c.is_ascii_hexdigit()));
    if !ok {
        return Err(format!("bad entity &{};", body));
    }
    *pos += end + 1;
    Ok(())
}

fn check_xml(input: &str) -> Result<(), String> {
    let b = input.as_bytes();
    let mut pos = 0usize;
    let mut stack: Vec<String> = Vec::new();
    let mut root_seen = false;
    let is_name_char = |c: u8| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b':';

    while pos < b.len() {
        if b[pos] == b'<' {
            let rest = &input[pos..];
            if rest.starts_with("</") {
                let end = rest.find('>').ok_or("unterminated closing tag")?;
                let name = rest[2..end].trim();
                match stack.pop() {
                    Some(open) if open == name => {}
                    Some(open) => {
                        return Err(format!("expected </{}> but found </{}>", open, name));
                    }
                    None => return Err("closing tag without opener".to_string()),
                }
                pos += end + 1;
                if stack.is_empty() {
                    if input[pos..].trim().is_empty() {
                        return Ok(());
                    }
                    return Err("content after root element".to_string());
                }
            } else if rest.starts_with("<!") || rest.starts_with("<?") {
                return Err("comment, doctype or processing instruction found".to_string());
            } else {
                // Opening tag.
                let mut i = pos + 1;
                while i < b.len() && is_name_char(b[i]) {
                    i += 1;
                }
                let name = &input[pos + 1..i];
                if name.is_empty() {
                    return Err(format!("empty tag name at byte {pos}"));
                }
                let mut self_close = false;
                loop {
                    while i < b.len() && b[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i >= b.len() {
                        return Err("end of input inside tag".to_string());
                    }
                    if b[i] == b'>' {
                        i += 1;
                        break;
                    }
                    if input[i..].starts_with("/>") {
                        self_close = true;
                        i += 2;
                        break;
                    }
                    // Attribute name.
                    let start = i;
                    while i < b.len() && is_name_char(b[i]) {
                        i += 1;
                    }
                    if i == start {
                        return Err(format!("unexpected byte in tag at {i}"));
                    }
                    while i < b.len() && b[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i >= b.len() || b[i] != b'=' {
                        return Err("attribute without =".to_string());
                    }
                    i += 1;
                    while i < b.len() && b[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i >= b.len() || b[i] != b'"' {
                        return Err("attribute value not double-quoted".to_string());
                    }
                    i += 1;
                    loop {
                        if i >= b.len() {
                            return Err("end of input inside attribute".to_string());
                        }
                        match b[i] {
                            b'"' => {
                                i += 1;
                                break;
                            }
                            b'<' => return Err("raw < inside attribute value".to_string()),
                            b'&' => check_entity(input, &mut i)?,
                            _ => i += 1,
                        }
                    }
                }
                if self_close {
                    if stack.is_empty() {
                        if root_seen {
                            return Err("multiple root elements".to_string());
                        }
                        if !input[i..].trim().is_empty() {
                            return Err("content after root element".to_string());
                        }
                        return Ok(());
                    }
                } else {
                    if stack.is_empty() {
                        if root_seen {
                            return Err("multiple root elements".to_string());
                        }
                        root_seen = true;
                    }
                    stack.push(name.to_string());
                }
                pos = i;
            }
        } else if b[pos] == b'&' {
            check_entity(input, &mut pos)?;
        } else {
            pos += 1;
        }
    }
    Err("unclosed elements at end of input".to_string())
}

fn assert_svg_ok(svg: &str) {
    check_xml(svg).expect("rendered SVG must be well-formed XML");
    assert!(!svg.contains("<!--"), "no XML comments allowed");
    assert!(!svg.contains("<script"), "no scripts allowed");
    assert!(!svg.contains("src="), "no external resource attributes");
    // `<use href="#…">` references in-document symbols; anything else is an
    // external link and forbidden.
    for part in svg.split("href=\"").skip(1) {
        assert!(part.starts_with('#'), "href must reference in-document ids");
    }
    assert!(!svg.contains("@import"), "no CSS imports");
    // The only absolute URL in the document is the SVG namespace itself.
    assert_eq!(
        svg.matches("http").count(),
        1,
        "only xmlns may contain a URL"
    );
    // url() paints are allowed only as internal fragment references.
    for part in svg.split("url(").skip(1) {
        assert!(
            part.starts_with('#'),
            "url() must reference in-document ids"
        );
    }
}

#[test]
fn renders_well_formed_svg_in_all_themes() {
    let input = sample_input();
    for theme in [Theme::Light, Theme::Dark, Theme::Auto] {
        let svg = render_matrix(&input, theme);
        assert_svg_ok(&svg);
    }
}

#[test]
fn exact_dimensions_match_layout_spec() {
    let input = sample_input(); // 3 columns, 3 rows
    let svg = render_matrix(&input, Theme::Light);
    // Column auto-fit: Devin 30px text and CodeBuddy 54px text stay at the
    // 96px minimum; OpenCode Zen (12 chars x 6px = 72px text) needs 98px.
    // width  = 10 + 132 + (96 + 96 + 98) + 10 = 442
    // height = 10 + 30 + 28 + 3*32 + 18 + 10 = 192
    assert!(
        svg.contains("width=\"442\" height=\"192\""),
        "got: {}",
        &svg[..200]
    );
    assert!(svg.contains("viewBox=\"0 0 442 192\""));
}

#[test]
fn empty_matrix_still_renders() {
    let mut input = sample_input();
    input.columns.clear();
    input.cells.clear();
    for theme in [Theme::Light, Theme::Dark, Theme::Auto] {
        assert_svg_ok(&render_matrix(&input, theme));
    }
}

#[test]
fn hostile_strings_are_escaped() {
    let mut input = sample_input();
    input.env_name = "<script>alert(\"xss\")</script> & friends".to_string();
    input.cells[0].agent_name = "a<>&\"'z".to_string();
    input.columns[0].provider_name = "</title><script>".to_string();
    let svg = render_matrix(&input, Theme::Light);
    assert_svg_ok(&svg);
    assert!(!svg.contains("<script>"));
    assert!(svg.contains("&lt;script&gt;"));
    assert!(svg.contains("&amp;"));
    assert!(svg.contains("&apos;"));
}

#[test]
fn long_names_are_truncated_with_title_fallback() {
    let mut input = sample_input();
    input.cells[0].agent_name =
        "Claude Code With An Extremely Long Name That Cannot Fit".to_string();
    let svg = render_matrix(&input, Theme::Light);
    assert_svg_ok(&svg);
    assert!(svg.contains('…'), "truncated text must use ellipsis");
    assert!(
        svg.contains("<title>Claude Code With An Extremely Long Name That Cannot Fit</title>"),
        "full name must be preserved in a title"
    );
}

#[test]
fn provider_headers_autofit_without_truncation() {
    // "OpenCode Zen" exceeds the old fixed 96px column budget; the column
    // must grow to fit it, so the full name renders with no ellipsis and no
    // truncation <title>.
    let input = sample_input();
    let svg = render_matrix(&input, Theme::Light);
    assert!(svg.contains("OpenCode Zen</text>"));
    assert!(
        !svg.contains("<title>OpenCode Zen</title>"),
        "auto-fitted header must not be truncated"
    );
}

#[test]
fn extremely_long_provider_names_still_truncate_beyond_the_cap() {
    let mut input = sample_input();
    input.columns[0].provider_name =
        "A Provider Name So Long It Cannot Possibly Fit Even The Widest Column".to_string();
    let svg = render_matrix(&input, Theme::Light);
    assert_svg_ok(&svg);
    assert!(
        svg.contains(
            "<title>A Provider Name So Long It Cannot Possibly Fit Even The Widest Column</title>"
        ),
        "names beyond MAX_COL_W fall back to truncation with a title"
    );
}

#[test]
fn short_names_are_not_truncated() {
    let mut input = sample_input();
    input.env_name = "env".to_string();
    for col in &mut input.columns {
        col.provider_name = "P".to_string();
    }
    for row in &mut input.cells {
        row.agent_name = "CC".to_string();
    }
    let svg = render_matrix(&input, Theme::Light);
    assert!(!svg.contains('…'));
}

#[test]
fn root_title_summarizes_matrix() {
    let input = sample_input();
    let svg = render_matrix(&input, Theme::Light);
    assert!(svg.contains("TokenSwitch compatibility matrix"));
    assert!(svg.contains("1 pass"));
    assert!(svg.contains("1 fail"));
    assert!(svg.contains("2 stale"));
    assert!(svg.contains("1 not run"));
    assert!(svg.contains("1 not configured"));
    assert!(svg.contains("1 not supported"));
    assert!(svg.contains("revision 12"));
}

#[test]
fn stale_cells_have_dashed_border_and_inner_symbol() {
    let input = sample_input();
    let svg = render_matrix(&input, Theme::Light);
    assert!(svg.contains("stroke-dasharray=\"3 2\""));
    // Stale(Pass) keeps the pass check mark.
    assert!(svg.contains('✓'));
}

#[test]
fn regression_draws_corner_triangle() {
    let input = sample_input();
    let svg = render_matrix(&input, Theme::Light);
    assert!(svg.contains("class=\"rgt\""), "regression triangle missing");
    assert!(
        svg.contains("regression"),
        "cell title should mention regression"
    );
}

#[test]
fn footer_shows_only_the_evidence_timestamp() {
    let input = sample_input();
    let svg = render_matrix(&input, Theme::Light);
    assert!(svg.contains("2026-12-17 20:05 UTC"));
    assert!(
        !svg.contains("rev 12"),
        "revision is a cache-invalidation detail, not viewer information"
    );
    assert!(
        !svg.contains("fresh"),
        "freshness counts duplicate what the cells and legend already show"
    );
    assert!(
        !svg.contains("status.example.com") && !svg.contains("some/path"),
        "the service host adds no viewer value and is never rendered"
    );
}

#[test]
fn legend_decodes_present_symbols_and_marks_only() {
    // The legend shares the footer line with the timestamp, so give the
    // matrix production-like width (long provider names autofit their
    // columns wider) for every entry to fit.
    let mut input = sample_input();
    for col in input.columns.iter_mut() {
        col.provider_name = format!("{} With A Fairly Long Provider Name", col.provider_name);
    }
    let svg = render_matrix(&input, Theme::Light);
    // The sample matrix exercises every state, so the full legend renders:
    // colored symbol + label pairs plus the stale and regression swatches.
    for label in [
        "pass",
        "partial",
        "fail",
        "error",
        "not run",
        "not configured",
        "not supported",
        "stale",
        "regression",
    ] {
        assert!(
            svg.contains(&format!(">{label}</text>")),
            "legend label {label} missing"
        );
    }

    // A matrix whose cells are all plain passes explains only what appears:
    // no stale swatch, no regression swatch, no failure vocabulary.
    let mut calm = sample_input();
    for row in calm.cells.iter_mut() {
        for cell in row.cells.iter_mut() {
            *cell = EmbedCell::new(CellState::Pass);
        }
    }
    // `calm` inherits the widened columns, so its one-entry legend fits too.
    let svg = render_matrix(&calm, Theme::Light);
    assert!(svg.contains(">pass</text>"));
    assert!(
        !svg.contains(">fail</text>"),
        "absent states are not explained"
    );
    assert!(
        !svg.contains("stroke-dasharray=\"2 2\""),
        "stale swatch only renders when a stale cell exists"
    );

    // In a narrow matrix the trailing entries yield to the timestamp: the
    // regression swatch is the first to go while the leading vocabulary
    // stays; cell tooltips still explain everything.
    // Match exact text elements: cell tooltips mention these words too.
    let narrow = render_matrix(&sample_input(), Theme::Light);
    assert!(
        !narrow.contains(">regression</text>"),
        "trailing legend entry dropped"
    );
    assert!(narrow.contains(">pass</text>"), "leading entries survive");
}

#[test]
fn short_rows_are_padded_and_long_rows_clamped() {
    let mut input = sample_input();
    input.cells[0].cells.clear(); // no cells at all: pads to NotConfigured
    input.cells[1].cells.truncate(1);
    assert_svg_ok(&render_matrix(&input, Theme::Light));

    // Over 50 rows/columns are clamped.
    let mut big = sample_input();
    big.columns = (0..60)
        .map(|i| EmbedColumn {
            provider_name: format!("P{i}"),
            provider_icon: "grok".to_string(),
        })
        .collect();
    big.cells = (0..60)
        .map(|i| EmbedRow {
            agent_name: format!("A{i}"),
            agent_icon: "pi".to_string(),
            agent_version: "2.1.0".to_string(),
            cells: vec![EmbedCell::new(CellState::Pass); 60],
        })
        .collect();
    let svg = render_matrix(&big, Theme::Light);
    assert_svg_ok(&svg);
    let width = 10 + 132 + 50 * 96 + 10;
    assert!(svg.contains(&format!("width=\"{width}\"")));
}

#[test]
fn etag_is_stable_and_sensitive() {
    let base = etag_for(12, Theme::Light, &["2026-12-17"]);
    assert_eq!(base, etag_for(12, Theme::Light, &["2026-12-17"]));
    assert!(base.starts_with("W/\"") && base.ends_with('"'));
    assert_ne!(
        base,
        etag_for(13, Theme::Light, &["2026-12-17"]),
        "revision must matter"
    );
    assert_ne!(
        base,
        etag_for(12, Theme::Dark, &["2026-12-17"]),
        "theme must matter"
    );
    assert_ne!(
        base,
        etag_for(12, Theme::Light, &["2026-12-18"]),
        "day must matter"
    );
    // Concatenation ambiguity guard: ["ab","c"] must differ from ["a","bc"].
    assert_ne!(
        etag_for(1, Theme::Light, &["ab", "c"]),
        etag_for(1, Theme::Light, &["a", "bc"])
    );
    assert_ne!(
        etag_for(1, Theme::Light, &[]),
        etag_for(1, Theme::Light, &[""])
    );
}

#[test]
fn etag_for_input_covers_content_influences() {
    let input = sample_input();
    let a = etag_for_input(&input, Theme::Auto);
    assert_eq!(a, etag_for_input(&input, Theme::Auto));
    let mut other = input.clone();
    other.stale_after_days = 7;
    assert_ne!(a, etag_for_input(&other, Theme::Auto));
    let mut other = input.clone();
    other.env_name = "other-env".to_string();
    assert_ne!(a, etag_for_input(&other, Theme::Auto));
}

#[test]
fn themes_produce_different_palettes() {
    let input = sample_input();
    let light = render_matrix(&input, Theme::Light);
    let dark = render_matrix(&input, Theme::Dark);
    let auto = render_matrix(&input, Theme::Auto);
    assert!(light.contains("#ECFDF5"), "light pass fill present");
    assert!(!light.contains("prefers-color-scheme"));
    assert!(dark.contains("#064E3B"), "dark pass fill present");
    assert!(!dark.contains("prefers-color-scheme"));
    assert!(auto.contains("#ECFDF5") && auto.contains("#064E3B"));
    assert!(auto.contains("@media (prefers-color-scheme:dark)"));
    // Same geometry regardless of theme.
    for svg in [&light, &dark, &auto] {
        assert!(svg.contains("width=\"442\" height=\"192\""));
    }
}

#[test]
fn xml_checker_itself_detects_broken_markup() {
    assert!(check_xml("<a><b/></a>").is_ok());
    assert!(check_xml("<a><b></a>").is_err());
    assert!(check_xml("<a><b></b>").is_err());
    assert!(check_xml("<a>1 & 2</a>").is_err());
    assert!(check_xml("<a>1 &amp; 2</a>").is_ok());
    assert!(check_xml("<a x='y'/>").is_err());
    assert!(check_xml("<!-- c --><a/>").is_err());
    assert!(check_xml("<a/><a/>").is_err());
}

#[test]
fn markdown_matrix_is_a_self_describing_table() {
    let input = sample_input();
    let md = render_markdown(&input);
    // Header: title, environment, evidence time, stale window.
    assert!(md.starts_with("# TokenSwitch compatibility matrix\n"));
    assert!(md.contains(&input.env_name));
    assert!(md.contains("2026-12-17 20:05 UTC"));
    // Legend fixes the full vocabulary for parsers regardless of presence.
    for word in [
        "`pass`",
        "`partial pass`",
        "`fail`",
        "`error`",
        "`not run`",
        "`not configured`",
        "`not supported`",
        "`(stale)` suffix",
        "`(regression)` suffix",
    ] {
        assert!(md.contains(word), "legend entry {word} missing");
    }
    // Table: one pipe row per agent, header row carries provider names.
    let header = md
        .lines()
        .find(|line| line.starts_with("| Agent"))
        .expect("table header");
    for col in &input.columns {
        assert!(header.contains(&col.provider_name), "column header missing");
    }
    let sep = md
        .lines()
        .find(|line| line.starts_with("| ---"))
        .expect("separator");
    assert_eq!(sep.matches("---").count(), input.columns.len() + 1);
    // The sample fixture exercises every state incl. stale + regression;
    // the table annotates both.
    assert!(md.contains("(stale)"), "stale annotated");
    assert!(md.contains("(regression)"), "regression annotated");
    // Agent rows carry name and version.
    assert!(
        md.contains("| Claude Code 2.1.0"),
        "agent version column missing"
    );
}

#[test]
fn markdown_escapes_pipes_and_collapses_whitespace_in_names() {
    let mut input = sample_input();
    input.columns[0].provider_name = "weird | pipe\nname".to_string();
    let md = render_markdown(&input);
    assert!(
        md.contains("weird \\| pipe name"),
        "pipes escaped, newlines collapsed: {md}"
    );
    // No raw pipe from the name breaks the table structure.
    let header = md
        .lines()
        .find(|line| line.starts_with("| Agent"))
        .expect("header");
    let bare_pipes = header.matches('|').count() - header.matches("\\|").count();
    assert_eq!(
        bare_pipes,
        input.columns.len() + 2,
        "table column count stable"
    );
}

#[test]
fn markdown_without_providers_says_so_instead_of_an_empty_table() {
    let mut input = sample_input();
    input.columns.clear();
    let md = render_markdown(&input);
    assert!(md.contains("No providers are published"));
    assert!(!md.contains("| ---"));
}

fn failure_input() -> FailureReportInput {
    FailureReportInput {
        env_name: "test-env".to_string(),
        generated_at: chrono::Utc
            .with_ymd_and_hms(2026, 12, 21, 6, 27, 0)
            .unwrap(),
        stale_after_days: 60,
        entries: vec![FailureEntry {
            agent_name: "Codex".to_string(),
            agent_version: "0.169.0".to_string(),
            provider_name: "OpenCode Zen".to_string(),
            status: "error".to_string(),
            stale: false,
            regressed: true,
            protocol: "responses".to_string(),
            cli_mode: "default".to_string(),
            model: String::new(),
            run_id: 41,
            tested_at: Some(1797816259665),
            steps: vec![
                FailureStep {
                    scenario: "basic".to_string(),
                    status: "pass".to_string(),
                    reason_code: String::new(),
                    detail: String::new(),
                    duration_ms: Some(5900),
                    attempts: 1,
                    exit_code: Some(0),
                },
                FailureStep {
                    scenario: "tool".to_string(),
                    status: "error".to_string(),
                    reason_code: "rate_limited".to_string(),
                    detail: "HTTP 429 from upstream, key sk-livekey123456 was throttled"
                        .to_string(),
                    duration_ms: Some(11900),
                    attempts: 2,
                    exit_code: Some(255),
                },
            ],
        }],
    }
}

#[test]
fn failure_report_lists_steps_and_redacted_error_details() {
    let md = render_failures_markdown(&failure_input());
    assert!(md.starts_with("# TokenSwitch failure report\n"));
    assert!(md.contains("## Codex 0.169.0 × OpenCode Zen"));
    assert!(md.contains("regression (did better before)"));
    // Step table: bilingual labels, compact durations, per-step status.
    assert!(md.contains("| basic (基础对话) | pass | 5.9s | 1 |"));
    assert!(md.contains("| tool (工具调用) | error | 11.9s | 2 |"));
    // Error detail only for the non-passing step, with reason + exit code.
    assert!(md.contains("### Error detail — tool (工具调用)"));
    assert!(!md.contains("### Error detail — basic"));
    assert!(md.contains("reason: `rate_limited` · exit code: 255"));
    // Model hidden when the operator keeps it private.
    assert!(!md.contains("Model:"));
}

#[test]
fn failure_report_never_echoes_credential_shapes() {
    let md = render_failures_markdown(&failure_input());
    // The fixture detail carries a token-shaped string; serve-time redaction
    // must strip it even though write-time redaction is the primary barrier.
    assert!(
        !md.contains("sk-livekey123456"),
        "credential shape survived: {md}"
    );
    assert!(md.contains("***"), "redaction marker present");
}

#[test]
fn failure_report_all_clear_when_nothing_fails() {
    let mut input = failure_input();
    input.entries.clear();
    let md = render_failures_markdown(&input);
    assert!(md.contains("every configured combination currently passes"));
    assert!(!md.contains("## Codex"));
}
