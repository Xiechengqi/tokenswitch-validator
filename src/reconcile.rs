//! Router reconciliation (PLAN §6.13): verify that inference traffic attributed
//! to a cell run actually appears in the Router's share request logs.
//!
//! Log sync from Client to Router retries with exponential backoff up to ~300s
//! plus jitter, so a miss is never terminal on first sight: the reconciler
//! rechecks at 30s/1m/2m/5m/10m and only concludes `not_found` after 30 minutes.

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::Deserialize;

/// Recheck schedule after the first miss, in seconds (§6.13).
pub const RECHECK_SCHEDULE_SECS: [i64; 5] = [30, 60, 120, 300, 600];
/// After this long without a match the result is terminally `not_found`.
pub const NOT_FOUND_AFTER_SECS: i64 = 30 * 60;

pub const STATUS_MATCHED: &str = "matched";
pub const STATUS_MISMATCH: &str = "mismatch";
pub const STATUS_PENDING: &str = "pending";
pub const STATUS_NOT_FOUND: &str = "missing";
pub const STATUS_SKIPPED: &str = "skipped";

#[derive(Debug, Clone)]
pub struct ReconcileJob {
    pub cell_result_id: i64,
    pub environment_id: i64,
    pub share_id: String,
    pub router_url: String,
    pub read_token: String,
    pub client_family: String,
    pub client_version: String,
    pub router_agent_key: String,
    pub started_at: i64,
    pub finished_at: i64,
    pub first_attempt_at: i64,
    pub attempts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileVerdict {
    Matched { request_count: u32 },
    Mismatch { fields: Vec<String> },
    Pending,
    NotFound,
    Skipped { reason: String },
}

impl ReconcileVerdict {
    pub fn status(&self) -> &'static str {
        match self {
            ReconcileVerdict::Matched { .. } => STATUS_MATCHED,
            ReconcileVerdict::Mismatch { .. } => STATUS_MISMATCH,
            ReconcileVerdict::Pending => STATUS_PENDING,
            ReconcileVerdict::NotFound => STATUS_NOT_FOUND,
            ReconcileVerdict::Skipped { .. } => STATUS_SKIPPED,
        }
    }

    pub fn detail(&self) -> String {
        match self {
            ReconcileVerdict::Matched { request_count } => {
                format!("matched {request_count} requests")
            }
            ReconcileVerdict::Mismatch { fields } => format!("mismatch: {}", fields.join(",")),
            ReconcileVerdict::Pending => "pending recheck".to_string(),
            ReconcileVerdict::NotFound => "no logs within 30 minutes".to_string(),
            ReconcileVerdict::Skipped { reason } => format!("skipped: {reason}"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct LogsResponse {
    #[serde(default)]
    logs: Vec<LogEntry>,
    #[serde(default)]
    items: Vec<LogEntry>,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct LogEntry {
    #[serde(default)]
    client_family: String,
    #[serde(default)]
    client_version: String,
    #[serde(default)]
    agent_key: String,
    #[serde(default)]
    status: Option<i64>,
    #[serde(default)]
    request_kind: String,
}

fn inference_count(entries: &[LogEntry]) -> u32 {
    entries
        .iter()
        .filter(|e| e.request_kind.is_empty() || e.request_kind == "inference" || e.request_kind == "generate")
        .count() as u32
}

/// Normalize a client version for comparison: strip leading `v` and build metadata.
pub fn normalize_version(v: &str) -> String {
    let v = v.trim().trim_start_matches('v');
    v.split('+').next().unwrap_or(v).to_string()
}

/// Compare one log batch against expectations. Pure for testability.
pub fn judge(entries: &[LogEntry], job: &ReconcileJob) -> ReconcileVerdict {
    if entries.is_empty() {
        return ReconcileVerdict::Pending;
    }
    let mut mismatches = Vec::new();
    let sample = &entries[0];
    if !job.client_family.is_empty() && !sample.client_family.is_empty() && sample.client_family != job.client_family {
        mismatches.push("client_family".to_string());
    }
    if !job.client_version.is_empty()
        && !sample.client_version.is_empty()
        && normalize_version(&sample.client_version) != normalize_version(&job.client_version)
    {
        mismatches.push("client_version".to_string());
    }
    if !job.router_agent_key.is_empty() && !sample.agent_key.is_empty() && sample.agent_key != job.router_agent_key {
        mismatches.push("agent_key".to_string());
    }
    if mismatches.is_empty() {
        ReconcileVerdict::Matched { request_count: inference_count(entries) }
    } else {
        ReconcileVerdict::Mismatch { fields: mismatches }
    }
}

/// One remote query round. Returns the entries seen in the window.
pub async fn query_logs(client: &reqwest::Client, job: &ReconcileJob) -> Result<Vec<LogEntry>> {
    let from = (job.started_at / 1000).saturating_sub(5);
    let until = (job.finished_at / 1000) + 60;
    let url = format!(
        "{}/v1/shares/{}/request-logs",
        job.router_url.trim_end_matches('/'),
        job.share_id
    );
    let mut entries = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..5 {
        let mut req = client
            .get(&url)
            .bearer_auth(&job.read_token)
            .query(&[
                ("from", from.to_string()),
                ("until", until.to_string()),
                ("limit", "100".to_string()),
            ]);
        if let Some(c) = &cursor {
            req = req.query(&[("cursor", c.clone())]);
        }
        let resp = req.send().await.context("request-logs send")?;
        if !resp.status().is_success() {
            anyhow::bail!("request-logs status {}", resp.status());
        }
        let page: LogsResponse = resp.json().await.context("request-logs json")?;
        let mut batch = page.logs;
        batch.extend(page.items);
        entries.extend(batch);
        match page.cursor {
            Some(c) if !c.is_empty() => cursor = Some(c),
            _ => break,
        }
    }
    Ok(entries)
}

/// Persist a terminal or pending verdict, bumping the environment revision.
pub fn persist_verdict(conn: &Connection, job: &ReconcileJob, verdict: &ReconcileVerdict, now: i64) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE cell_results SET reconcile_status = ?2, reconcile_detail = ?3 WHERE id = ?1",
        rusqlite::params![job.cell_result_id, verdict.status(), verdict.detail()],
    )?;
    tx.execute(
        "UPDATE environments SET revision = revision + 1 WHERE id = ?1",
        [job.environment_id],
    )?;
    tx.execute(
        "INSERT INTO audit_log (at, actor_ip, action, detail) VALUES (?1, '', 'reconcile', ?2)",
        rusqlite::params![
            now,
            format!("cell {} -> {}", job.cell_result_id, verdict.status())
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Whether another recheck is due, and when the next one should happen.
pub fn next_recheck_delay_secs(job: &ReconcileJob, now_secs: i64) -> Option<i64> {
    let elapsed = now_secs - job.first_attempt_at / 1000;
    if elapsed >= NOT_FOUND_AFTER_SECS {
        return None;
    }
    let idx = (job.attempts as usize).min(RECHECK_SCHEDULE_SECS.len() - 1);
    Some(RECHECK_SCHEDULE_SECS[idx])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> ReconcileJob {
        ReconcileJob {
            cell_result_id: 1,
            environment_id: 1,
            share_id: "share-x".into(),
            router_url: "https://router.test".into(),
            read_token: "tok".into(),
            client_family: "pi".into(),
            client_version: "1.7.0".into(),
            router_agent_key: "pi".into(),
            started_at: 1000,
            finished_at: 2000,
            first_attempt_at: 0,
            attempts: 0,
        }
    }

    fn entry(family: &str, version: &str, agent: &str) -> LogEntry {
        LogEntry {
            client_family: family.into(),
            client_version: version.into(),
            agent_key: agent.into(),
            status: Some(200),
            request_kind: "inference".into(),
        }
    }

    #[test]
    fn empty_is_pending() {
        assert_eq!(judge(&[], &job()), ReconcileVerdict::Pending);
    }

    #[test]
    fn full_match() {
        let entries = vec![entry("pi", "1.7.0", "pi")];
        assert_eq!(
            judge(&entries, &job()),
            ReconcileVerdict::Matched { request_count: 1 }
        );
    }

    #[test]
    fn version_normalization() {
        assert_eq!(normalize_version("v1.7.0+build5"), "1.7.0");
        let entries = vec![entry("pi", "v1.7.0+99", "pi")];
        assert!(matches!(judge(&entries, &job()), ReconcileVerdict::Matched { .. }));
    }

    #[test]
    fn family_mismatch() {
        let entries = vec![entry("codex", "1.7.0", "pi")];
        match judge(&entries, &job()) {
            ReconcileVerdict::Mismatch { fields } => assert_eq!(fields, vec!["client_family"]),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn recheck_schedule() {
        let mut j = job();
        j.first_attempt_at = 1000;
        j.attempts = 0;
        assert_eq!(next_recheck_delay_secs(&j, 1001), Some(30));
        j.attempts = 3;
        assert_eq!(next_recheck_delay_secs(&j, 1001), Some(300));
        j.first_attempt_at = 0;
        assert_eq!(next_recheck_delay_secs(&j, 2000), None);
    }
}
