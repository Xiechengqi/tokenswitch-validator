//! Plain-text Markdown failure report for AI agents and crawlers, served at
//! `/embed/failures.md`. Client and router maintainers hand this document to
//! an agent (or read it themselves) to diagnose why a combination fails.
//!
//! Privacy boundary, same discipline as the matrix renderers: the input
//! structs simply have no fields for keys, endpoints, command lines, artifacts
//! or raw output excerpts. `detail` strings are already redacted when stored
//! (§6.11) and re-redacted here against credential shapes as defense in depth;
//! the model name is only present when the operator opted into
//! `public_show_models`.

use crate::runner::redact::redact_text;
use chrono::{DateTime, Utc};

/// Everything the failure report is allowed to know.
#[derive(Debug, Clone)]
pub struct FailureReportInput {
    pub env_name: String,
    pub generated_at: DateTime<Utc>,
    /// Revalidation window in days, for the stale annotation explanation.
    pub stale_after_days: u32,
    pub entries: Vec<FailureEntry>,
}

/// One non-passing agent × provider combination at its latest test.
#[derive(Debug, Clone)]
pub struct FailureEntry {
    pub agent_name: String,
    /// Version the agent reported at test time.
    pub agent_version: String,
    pub provider_name: String,
    /// Matrix vocabulary: "partial pass" | "fail" | "error".
    pub status: String,
    pub stale: bool,
    pub regressed: bool,
    pub protocol: String,
    pub cli_mode: String,
    /// Empty when the operator keeps model names private.
    pub model: String,
    pub run_id: i64,
    /// Finish time of the underlying test, millis since epoch.
    pub tested_at: Option<i64>,
    pub steps: Vec<FailureStep>,
}

/// One scenario step of a failing combination.
#[derive(Debug, Clone)]
pub struct FailureStep {
    /// Scenario key: "basic" | "tool" | "multi_turn".
    pub scenario: String,
    /// Step vocabulary: "pass" | "fail" | "error" | "skipped" | "cancelled".
    pub status: String,
    pub reason_code: String,
    /// Short curated error, redacted at write time and again at render time.
    pub detail: String,
    pub duration_ms: Option<i64>,
    pub attempts: i64,
    pub exit_code: Option<i64>,
}

/// Chinese display names mirroring the admin UI, so a reader can map the
/// report onto what the dashboard shows.
fn scenario_zh(key: &str) -> &'static str {
    match key {
        "basic" => "基础对话",
        "tool" => "工具调用",
        "multi_turn" => "多轮续聊",
        _ => "",
    }
}

pub fn render_failures_markdown(input: &FailureReportInput) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str("# TokenSwitch failure report\n\n");
    out.push_str(
        "> Current non-passing agent CLI × provider combinations, with per-step \
         results and error details, for client and router troubleshooting. \
         Combinations not listed here are passing, not configured, not supported, \
         or never tested.\n\n",
    );
    out.push_str(&format!("- Environment: {}\n", input.env_name));
    out.push_str(&format!(
        "- Evidence as of: {}\n",
        input.generated_at.format("%Y-%m-%d %H:%M UTC")
    ));
    out.push_str(&format!(
        "- `(stale)` means the result is older than the {}-day revalidation window.\n",
        input.stale_after_days
    ));
    out.push_str(
        "- Step keys: `basic` (基础对话 basic conversation), `tool` (工具调用 tool calling), \
         `multi_turn` (多轮续聊 multi-turn continuation)\n\n",
    );

    if input.entries.is_empty() {
        out.push_str("No failing combinations: every configured combination currently passes.\n");
        return out;
    }

    for entry in &input.entries {
        let agent = if entry.agent_version.trim().is_empty() {
            entry.agent_name.clone()
        } else {
            format!("{} {}", entry.agent_name, entry.agent_version.trim())
        };
        out.push_str(&format!("\n## {agent} × {}\n\n", entry.provider_name));

        let mut facts = format!("- Status: {} · run #{}", entry.status, entry.run_id);
        if entry.stale {
            facts.push_str(" · (stale)");
        }
        if entry.regressed {
            facts.push_str(" · regression (did better before)");
        }
        if let Some(tested) = entry.tested_at.and_then(DateTime::from_timestamp_millis) {
            facts.push_str(&format!(
                " · tested {}",
                tested.format("%Y-%m-%d %H:%M UTC")
            ));
        }
        facts.push('\n');
        out.push_str(&facts);

        let mut env_line = format!("- Protocol: {}", entry.protocol);
        if !entry.cli_mode.trim().is_empty() {
            env_line.push_str(&format!(" · CLI mode: {}", entry.cli_mode.trim()));
        }
        if !entry.model.trim().is_empty() {
            env_line.push_str(&format!(" · Model: {}", entry.model.trim()));
        }
        env_line.push('\n');
        out.push_str(&env_line);

        out.push_str("\n| Step | Result | Duration | Attempts |\n| --- | --- | --- | --- |\n");
        for step in &entry.steps {
            let zh = scenario_zh(&step.scenario);
            let label = if zh.is_empty() {
                step.scenario.clone()
            } else {
                format!("{} ({zh})", step.scenario)
            };
            let duration = step
                .duration_ms
                .map(|ms| format!("{:.1}s", ms as f64 / 1000.0))
                .unwrap_or_else(|| "—".to_string());
            out.push_str(&format!(
                "| {} | {} | {} | {} |\n",
                label, step.status, duration, step.attempts
            ));
        }

        // Error detail blocks for every non-passing step that has anything to
        // say: reason code, exit code and the curated redacted message.
        for step in entry
            .steps
            .iter()
            .filter(|step| step.status != "pass" && step.status != "skipped")
        {
            let zh = scenario_zh(&step.scenario);
            let label = if zh.is_empty() {
                step.scenario.clone()
            } else {
                format!("{} ({zh})", step.scenario)
            };
            out.push_str(&format!("\n### Error detail — {label}\n\n"));
            let mut meta = Vec::new();
            if !step.reason_code.is_empty() {
                meta.push(format!("reason: `{}`", step.reason_code));
            }
            if let Some(code) = step.exit_code {
                meta.push(format!("exit code: {code}"));
            }
            if !meta.is_empty() {
                out.push_str(&format!("{}\n\n", meta.join(" · ")));
            }
            let detail = redact_text(step.detail.trim(), &[] as &[&str]);
            if detail.is_empty() {
                out.push_str("No further detail was captured.\n");
            } else {
                out.push_str(&format!("```\n{detail}\n```\n"));
            }
        }
    }
    out
}
